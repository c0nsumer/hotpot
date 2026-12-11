//! Streaming GPX reader.
//!
//! A GPX file can hold any number of `<trk>` elements (some apps export a
//! whole history as one multi-gigabyte file), so this is a pull parser which
//! hands back one track at a time and never holds more than the current track
//! in memory.
//!
//! It is also deliberately forgiving. Exporters write user-typed text into
//! `<name>`, `<desc>`, etc without escaping it (`R&R`, `I <3 this`,
//! `<angryface>`), which isn't XML and which no XML parser can be configured
//! to accept. So the content of those free text elements never goes through
//! the XML parser: everything up to the closing tag is read as-is. A track
//! which still can't be read (eg: a bad coordinate) fails on its own, and the
//! tracks after it are unaffected.

use std::borrow::Cow;
use std::collections::HashMap;
use std::io::{BufRead, Read};

use anyhow::{Context, Result, anyhow};
use geo_types::{LineString, MultiLineString, Point};
use quick_xml::events::attributes::Attributes;
use quick_xml::events::{BytesStart, Event};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::activity::RawActivity;
use crate::track_stats::{TrackPoint, TrackStats};

/// Elements which hold only text, per the GPX schema, wherever they appear.
fn is_free_text(tag: &[u8]) -> bool {
    matches!(
        tag,
        b"name" | b"desc" | b"cmt" | b"src" | b"type" | b"keywords" | b"text"
    )
}

fn is_track_structure(tag: &[u8]) -> bool {
    matches!(tag, b"trk" | b"trkseg" | b"trkpt")
}

/// Longest free text element we'll read. Past this it's not a name or a
/// description, something is wrong with the file.
const MAX_FREE_TEXT: usize = 1 << 20;

enum FreeText {
    /// The closing tag was found; the buffer holds the raw content.
    Closed,
    /// Ran into (and consumed) a `<trk>`, `<trkseg>`, or `<trkpt>` tag, opening
    /// or closing, so the element was never closed.
    Unclosed {
        tag_is_trk: bool,
        closing: bool,
    },
    TooLong,
    Eof,
}

/// Read the content of the free text element `name` straight from the
/// underlying reader, up to and including its closing tag, without treating
/// any of it as XML.
fn read_free_text<R: BufRead>(reader: &mut R, name: &[u8], out: &mut Vec<u8>) -> Result<FreeText> {
    out.clear();

    loop {
        let start = out.len();
        let limit = (MAX_FREE_TEXT - start) as u64;
        reader.by_ref().take(limit).read_until(b'>', out)?;

        let chunk = &out[start..];
        if !chunk.ends_with(b">") {
            return Ok(match out.len() {
                MAX_FREE_TEXT.. => FreeText::TooLong,
                _ => FreeText::Eof,
            });
        }

        // The chunk ends with some `<...>`, or with a `>` the user typed.
        let Some(lt) = chunk.iter().rposition(|&b| b == b'<') else {
            continue;
        };
        let tag = &chunk[lt + 1..chunk.len() - 1];
        let (closing, tag) = match tag.strip_prefix(b"/") {
            Some(tag) => (true, tag),
            None => (false, tag),
        };

        if closing && tag == name {
            out.truncate(start + lt);
            return Ok(FreeText::Closed);
        }

        // No real name or description contains track structure, so the
        // closing tag is missing. Stop before this swallows the track.
        let end = tag
            .iter()
            .position(|b| b.is_ascii_whitespace() || *b == b'/')
            .unwrap_or(tag.len());
        let local = tag[..end].rsplit(|&b| b == b':').next().unwrap_or_default();
        if is_track_structure(local) {
            return Ok(FreeText::Unclosed {
                tag_is_trk: local == b"trk",
                closing,
            });
        }
    }
}

/// Turn raw free text into a string, resolving the entities which are there
/// and keeping everything else exactly as typed.
fn unescape_free_text(raw: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(raw);
    let text = text.trim();

    let cdata = text
        .strip_prefix("<![CDATA[")
        .and_then(|t| t.strip_suffix("]]>"));
    let text = match cdata {
        Some(cdata) => cdata.trim().to_owned(),
        None => {
            let mut out = String::with_capacity(text.len());
            let mut rest = text;
            while let Some(amp) = rest.find('&') {
                out.push_str(&rest[..amp]);
                rest = &rest[amp + 1..];

                match rest
                    .split_once(';')
                    .and_then(|(entity, after)| Some((resolve_entity(entity)?, after)))
                {
                    Some((resolved, after)) => {
                        out.push_str(&resolved);
                        rest = after;
                    }
                    // A bare `&`, or an entity we don't know (`R&B;`).
                    None => out.push('&'),
                }
            }
            out.push_str(rest);
            out
        }
    };

    (!text.is_empty()).then_some(text)
}

fn resolve_entity(entity: &str) -> Option<Cow<'static, str>> {
    if let Some(number) = entity.strip_prefix('#') {
        let code = match number.strip_prefix('x') {
            Some(hex) => u32::from_str_radix(hex, 16).ok()?,
            None => number.parse().ok()?,
        };
        return Some(Cow::Owned(char::from_u32(code)?.to_string()));
    }

    quick_xml::escape::resolve_xml_entity(entity).map(Cow::Borrowed)
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum State {
    Root,
    Metadata,
    MetadataTime,
    Trk,
    /// Inside a `<link>` or `<extensions>` child of `<trk>`. These can hold
    /// their own `<type>`/`<name>` elements which aren't about the track.
    TrkIgnored(&'static [u8]),
    TrkSeg,
    TrkPt,
    TrkPtElevation,
    TrkPtTime,
    /// Inside a `<trk>` which has already failed, waiting for it to end.
    TrkFailed,
}

#[derive(Default)]
struct Track {
    name: Option<String>,
    activity_type: Option<String>,
    description: Option<String>,

    lines: Vec<LineString>,
    current_line: Vec<Point>,
    points: Vec<TrackPoint>,

    error: Option<anyhow::Error>,
}

struct GpxMachine {
    state: State,
    creator: Option<String>,
    metadata_time: Option<OffsetDateTime>,

    track: Track,
    current_point: Option<TrackPoint>,

    /// Set whenever a `<trk>` ends, taken by the iterator.
    finished: Option<Result<Option<RawActivity>>>,
}

impl GpxMachine {
    fn in_track(&self) -> bool {
        !matches!(
            self.state,
            State::Root | State::Metadata | State::MetadataTime
        )
    }

    fn open(&mut self, tag: &[u8], attrs: Attributes) {
        match self.state {
            // A new track always starts here, whatever came before it.
            _ if tag == b"trk" => {
                if self.in_track() {
                    self.fail_track(anyhow!("<trk> was not closed"));
                    self.finish_track();
                }
                self.track = Track::default();
                self.state = State::Trk;
            }

            State::Root => match tag {
                b"gpx" => self.creator = attribute(attrs, b"creator"),
                b"metadata" => self.state = State::Metadata,
                _ => {}
            },

            State::Metadata if tag == b"time" => self.state = State::MetadataTime,

            State::Trk | State::TrkIgnored(_) if tag == b"trkseg" => self.state = State::TrkSeg,

            State::Trk => match tag {
                b"link" => self.state = State::TrkIgnored(b"link"),
                b"extensions" => self.state = State::TrkIgnored(b"extensions"),
                _ => {}
            },

            State::TrkSeg if tag == b"trkpt" => match parse_point(attrs) {
                Ok(pt) => {
                    self.current_point = Some(pt);
                    self.state = State::TrkPt;
                }
                Err(err) => self.fail_track(err),
            },

            State::TrkPt => match tag {
                b"ele" => self.state = State::TrkPtElevation,
                b"time" => self.state = State::TrkPtTime,
                _ => {}
            },

            _ => {}
        }
    }

    fn close(&mut self, tag: &[u8]) {
        match self.state {
            _ if tag == b"trk" => {
                if self.in_track() {
                    self.finish_track();
                }
            }

            State::Metadata if tag == b"metadata" => self.state = State::Root,
            State::MetadataTime => match tag {
                b"time" => self.state = State::Metadata,
                b"metadata" => self.state = State::Root,
                _ => {}
            },

            State::TrkIgnored(ignored) if tag == ignored => self.state = State::Trk,

            State::TrkSeg if tag == b"trkseg" => {
                self.end_line();
                self.state = State::Trk;
            }

            State::TrkPt | State::TrkPtElevation | State::TrkPtTime => match tag {
                b"trkpt" => {
                    if let Some(pt) = self.current_point.take() {
                        self.track.current_line.push(pt.point);
                        self.track.points.push(pt);
                    }
                    self.state = State::TrkSeg;
                }
                b"ele" | b"time" => self.state = State::TrkPt,
                _ => {}
            },

            _ => {}
        }
    }

    fn text(&mut self, bytes: &[u8]) {
        match self.state {
            State::MetadataTime => self.metadata_time = parse_time(bytes),

            State::TrkPtTime => {
                if let Some(pt) = self.current_point.as_mut() {
                    pt.timestamp = parse_time(bytes).map(OffsetDateTime::unix_timestamp);
                }
            }

            State::TrkPtElevation => {
                if let Some(pt) = self.current_point.as_mut() {
                    pt.elevation = str::from_utf8(bytes)
                        .ok()
                        .and_then(|t| t.trim().parse().ok());
                }
            }

            _ => {}
        }
    }

    /// The content of a free text element. Only the ones directly inside
    /// `<trk>` are of any use.
    fn free_text(&mut self, tag: &[u8], raw: &[u8]) {
        if self.state != State::Trk {
            return;
        }

        match tag {
            b"name" => self.track.name = unescape_free_text(raw),
            b"type" => self.track.activity_type = unescape_free_text(raw),
            b"desc" => self.track.description = unescape_free_text(raw),
            _ => {}
        }
    }

    fn end_line(&mut self) {
        let line = std::mem::take(&mut self.track.current_line);
        if !line.is_empty() {
            self.track.lines.push(LineString::from(line));
        }
    }

    /// Give up on the current track, keeping the first reason why.
    fn fail_track(&mut self, err: anyhow::Error) {
        if self.track.error.is_none() {
            self.track = Track {
                name: self.track.name.take(),
                error: Some(err),
                ..Track::default()
            };
        }
        self.current_point = None;
        self.state = State::TrkFailed;
    }

    fn finish_track(&mut self) {
        self.end_line();
        self.state = State::Root;

        let track = std::mem::take(&mut self.track);
        self.finished = Some(self.build_activity(track));
    }

    fn build_activity(&self, track: Track) -> Result<Option<RawActivity>> {
        let Track {
            name: mut title,
            mut activity_type,
            description,
            lines,
            points,
            error,
            ..
        } = track;

        if let Some(err) = error {
            return Err(match title {
                Some(title) => err.context(format!("in track {title:?}")),
                None => err,
            });
        }

        // rubiTrack has no <type>. It appends the activity type to the name
        // instead: "Some Trail ---- Mountain Biking".
        let is_rubitrack = self
            .creator
            .as_deref()
            .is_some_and(|c| c.starts_with("rubiTrack"));
        if is_rubitrack
            && activity_type.is_none()
            && let Some((name, ty)) = title.as_deref().and_then(|t| t.rsplit_once(" ---- "))
        {
            activity_type = Some(ty.trim().to_owned());
            title = Some(name.trim().to_owned());
        }

        let mut properties = HashMap::new();

        if let Some(ty) = activity_type {
            // Skip virtual activities. <type> is free form, so this won't be exhaustive.
            if ty.starts_with("Virtual") || ty.starts_with("virtual") {
                return Ok(None);
            }

            properties.insert("activity_type".to_owned(), serde_json::Value::String(ty));
        }

        if points.is_empty() {
            return Ok(None);
        }

        if let Some(desc) = description {
            properties.insert("description".to_owned(), serde_json::Value::String(desc));
        }

        TrackStats::from_points(&points).merge_into(&mut properties);

        // <metadata><time> describes the file, which is only a good stand-in
        // when the track itself has no timestamps.
        let start_time = points
            .iter()
            .find_map(|pt| pt.timestamp)
            .and_then(|ts| OffsetDateTime::from_unix_timestamp(ts).ok())
            .or(self.metadata_time);

        Ok(Some(RawActivity {
            title,
            start_time,
            tracks: MultiLineString::new(lines),
            properties,
        }))
    }
}

fn attribute(attrs: Attributes, key: &[u8]) -> Option<String> {
    attrs
        .flatten()
        .find(|attr| attr.key.as_ref() == key)
        .map(|attr| String::from_utf8_lossy(&attr.value).into_owned())
}

fn parse_point(attrs: Attributes) -> Result<TrackPoint> {
    let mut lat = None;
    let mut lng = None;

    for attr in attrs.flatten() {
        let Ok(value) = str::from_utf8(&attr.value) else {
            continue;
        };
        match attr.key.as_ref() {
            b"lat" => lat = Some(value.trim().parse::<f64>().context("invalid latitude")?),
            b"lon" => lng = Some(value.trim().parse::<f64>().context("invalid longitude")?),
            _ => {}
        }
    }

    Ok(TrackPoint {
        point: Point::new(
            lng.context("trackpoint missing longitude")?,
            lat.context("trackpoint missing latitude")?,
        ),
        elevation: None,
        timestamp: None,
    })
}

fn parse_time(bytes: &[u8]) -> Option<OffsetDateTime> {
    let text = str::from_utf8(bytes).ok()?.trim();
    OffsetDateTime::parse(text, &Rfc3339)
        // Some writers leave the offset off, the spec says UTC.
        .or_else(|_| OffsetDateTime::parse(&format!("{text}Z"), &Rfc3339))
        .ok()
}

/// Iterator over the `<trk>` elements of a GPX file, yielding one item per
/// track in file order:
///
/// - `Ok(Some(_))`: an activity.
/// - `Ok(None)`: a track to skip (no points, or a virtual activity).
/// - `Err(_)`: a track which couldn't be read. Later tracks are still
///   yielded, unless the file itself is unreadable from that point on, in
///   which case this is the last item.
///
/// Every `<trk>` yields exactly one item, so an item's position is the
/// track's position in the file.
pub struct GpxTracks<R: BufRead> {
    xml: quick_xml::Reader<R>,
    buf: Vec<u8>,
    text_buf: Vec<u8>,
    machine: GpxMachine,
    done: bool,
}

impl<R: BufRead> GpxTracks<R> {
    pub fn new(reader: R) -> Self {
        let mut xml = quick_xml::Reader::from_reader(reader);

        // Be lenient: none of these checks are needed to find the track
        // points, and end tags can't be checked anyway as free text is read
        // (closing tag included) behind the XML reader's back.
        let config = xml.config_mut();
        config.allow_dangling_amp = true;
        config.allow_unmatched_ends = true;
        config.check_end_names = false;

        Self {
            xml,
            buf: Vec::new(),
            text_buf: Vec::new(),
            machine: GpxMachine {
                state: State::Root,
                creator: None,
                metadata_time: None,
                track: Track::default(),
                current_point: None,
                finished: None,
            },
            done: false,
        }
    }

    /// Called right after the start tag of a free text element.
    fn read_free_text(&mut self, name: &[u8], tag: &[u8]) -> Result<()> {
        let machine = &mut self.machine;

        match read_free_text(self.xml.get_mut(), name, &mut self.text_buf)? {
            FreeText::Closed => machine.free_text(tag, &self.text_buf),

            FreeText::Unclosed {
                tag_is_trk,
                closing,
            } => {
                if machine.in_track() {
                    let tag = String::from_utf8_lossy(tag);
                    machine.fail_track(anyhow!("<{tag}> was not closed"));
                }
                // The tag which stopped us is gone from the input, so act on
                // it here to keep one item per <trk>.
                match (tag_is_trk, closing) {
                    (true, true) => machine.close(b"trk"),
                    (true, false) => machine.open(b"trk", Attributes::new("", 0)),
                    (false, _) => {}
                }
            }

            FreeText::TooLong => {
                if machine.in_track() {
                    let tag = String::from_utf8_lossy(tag);
                    machine.fail_track(anyhow!("<{tag}> is too long"));
                }
            }

            FreeText::Eof => {}
        }

        Ok(())
    }

    fn step(&mut self) -> Result<()> {
        self.buf.clear();
        let machine = &mut self.machine;

        let event = match self.xml.read_event_into(&mut self.buf) {
            Ok(event) => event,

            // Still readable past this point, but don't trust the track.
            Err(quick_xml::Error::IllFormed(err)) => {
                if machine.in_track() {
                    machine.fail_track(err.into());
                }
                return Ok(());
            }

            Err(err) => return Err(err.into()),
        };

        match event {
            Event::Start(e) if is_free_text(e.local_name().as_ref()) => {
                let (name, tag) = name_and_tag(&e);
                self.read_free_text(&name, &tag)?;
            }
            Event::Start(e) => machine.open(e.local_name().as_ref(), e.attributes()),
            Event::Empty(e) => {
                let tag = e.local_name();
                machine.open(tag.as_ref(), e.attributes());
                machine.close(tag.as_ref());
            }
            Event::End(e) => machine.close(e.local_name().as_ref()),
            Event::Text(t) => machine.text(&t),
            Event::CData(t) => machine.text(&t),
            Event::Eof => {
                self.done = true;
                if machine.in_track() {
                    machine.fail_track(anyhow!("file ends inside a <trk>"));
                    machine.finish_track();
                }
            }
            _ => {}
        }

        Ok(())
    }
}

/// The qualified and local names of a tag, detached from the read buffer.
fn name_and_tag(e: &BytesStart) -> (Vec<u8>, Vec<u8>) {
    (e.name().as_ref().to_vec(), e.local_name().as_ref().to_vec())
}

impl<R: BufRead> Iterator for GpxTracks<R> {
    type Item = Result<Option<RawActivity>>;

    fn next(&mut self) -> Option<Self::Item> {
        while !self.done {
            if let Err(err) = self.step() {
                self.done = true;
                return Some(Err(err.context("unreadable GPX, stopping here")));
            }

            if let Some(result) = self.machine.finished.take() {
                return Some(result);
            }
        }

        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_all(gpx: &str) -> Vec<Result<Option<RawActivity>>> {
        GpxTracks::new(gpx.as_bytes()).collect()
    }

    fn parse(gpx: &str) -> Option<RawActivity> {
        let mut tracks = parse_all(gpx);
        assert_eq!(tracks.len(), 1, "expected a single track");
        tracks.remove(0).expect("parse should not error")
    }

    fn string_prop<'a>(activity: &'a RawActivity, key: &str) -> Option<&'a str> {
        activity.properties.get(key).and_then(|v| v.as_str())
    }

    const BASIC: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<gpx creator="test" version="1.1" xmlns="http://www.topografix.com/GPX/1/1">
  <metadata>
    <name>ignored metadata name</name>
    <time>2014-10-06T22:20:00Z</time>
  </metadata>
  <trk>
    <name>Afternoon Run</name>
    <type>running</type>
    <trkseg>
      <trkpt lat="43.0702820" lon="-89.3907330">
        <ele>260.2</ele>
        <time>2014-10-06T22:20:33Z</time>
      </trkpt>
      <trkpt lat="43.0702320" lon="-89.3907800">
        <ele>260.3</ele>
        <time>2014-10-06T22:20:43Z</time>
      </trkpt>
      <trkpt lat="43.0701880" lon="-89.3908150">
        <ele>262.3</ele>
        <time>2014-10-06T22:20:53Z</time>
      </trkpt>
    </trkseg>
  </trk>
</gpx>"#;

    /// A track with two made-up points, and whatever `inner` adds before them.
    fn trk(inner: &str) -> String {
        format!(
            r#"<trk>{inner}<trkseg>
                <trkpt lat="1.0" lon="2.0"><time>2020-01-01T00:00:00Z</time></trkpt>
                <trkpt lat="1.001" lon="2.001"><time>2020-01-01T00:01:00Z</time></trkpt>
            </trkseg></trk>"#
        )
    }

    fn gpx(tracks: &[String]) -> String {
        format!(r#"<gpx creator="test">{}</gpx>"#, tracks.join("\n"))
    }

    #[test]
    fn parses_basic_activity() {
        let activity = parse(BASIC).expect("expected an activity");

        // Title comes from <trk><name>, not the <metadata><name>.
        assert_eq!(activity.title.as_deref(), Some("Afternoon Run"));

        // Start time comes from the first point, not <metadata><time>.
        let expected_start = OffsetDateTime::parse("2014-10-06T22:20:33Z", &Rfc3339).unwrap();
        assert_eq!(activity.start_time, Some(expected_start));

        assert_eq!(string_prop(&activity, "activity_type"), Some("running"));
        assert!(activity.properties.contains_key("total_distance"));
        assert!(activity.properties.contains_key("elevation_gain"));

        assert_eq!(activity.tracks.0.len(), 1, "one segment => one line");
        let line = &activity.tracks.0[0];
        assert_eq!(line.0.len(), 3);

        // Coordinates are stored as (lng, lat).
        assert!((line.0[0].x - (-89.390_733)).abs() < 1e-6);
        assert!((line.0[0].y - 43.070_282).abs() < 1e-6);
    }

    #[test]
    fn metadata_time_is_the_fallback_start_time() {
        let gpx = r#"<gpx>
            <metadata><time>2014-10-06T22:20:00Z</time></metadata>
            <trk><trkseg>
                <trkpt lat="1.0" lon="2.0"/>
                <trkpt lat="1.001" lon="2.001"/>
            </trkseg></trk>
        </gpx>"#;
        let activity = parse(gpx).expect("expected an activity");
        let expected = OffsetDateTime::parse("2014-10-06T22:20:00Z", &Rfc3339).unwrap();
        assert_eq!(activity.start_time, Some(expected));
        assert!(activity.title.is_none());
    }

    #[test]
    fn every_track_is_its_own_activity() {
        let gpx = format!(
            r#"<gpx creator="test">
            <trk><name>one</name><type>hike</type><trkseg>
                <trkpt lat="1.0" lon="2.0"><time>2020-01-01T00:00:00Z</time></trkpt>
                <trkpt lat="1.001" lon="2.001"><time>2020-01-01T00:10:00Z</time></trkpt>
            </trkseg></trk>
            <trk><name>two</name><type>ride</type><trkseg>
                <trkpt lat="3.0" lon="4.0"><time>2021-06-01T00:00:00Z</time></trkpt>
                <trkpt lat="3.001" lon="4.001"><time>2021-06-01T00:10:00Z</time></trkpt>
                <trkpt lat="3.002" lon="4.002"><time>2021-06-01T00:20:00Z</time></trkpt>
            </trkseg></trk>
            {}
            </gpx>"#,
            trk("")
        );

        let tracks: Vec<_> = parse_all(&gpx)
            .into_iter()
            .map(|t| t.unwrap().unwrap())
            .collect();
        assert_eq!(tracks.len(), 3);

        assert_eq!(tracks[0].title.as_deref(), Some("one"));
        assert_eq!(string_prop(&tracks[0], "activity_type"), Some("hike"));
        assert_eq!(tracks[0].start_time.unwrap().year(), 2020);
        assert_eq!(tracks[0].tracks.0[0].0.len(), 2);

        assert_eq!(tracks[1].title.as_deref(), Some("two"));
        assert_eq!(string_prop(&tracks[1], "activity_type"), Some("ride"));
        assert_eq!(tracks[1].start_time.unwrap().year(), 2021);
        assert_eq!(tracks[1].tracks.0[0].0.len(), 3);
        assert_eq!(tracks[1].properties["elapsed_time"], 1200);

        // Nothing leaks from the previous track.
        assert!(tracks[2].title.is_none());
        assert!(!tracks[2].properties.contains_key("activity_type"));
    }

    #[test]
    fn entities_in_free_text_are_resolved() {
        let gpx = BASIC
            .replace("Afternoon Run", "x&amp;y &#39;z&#x27;")
            .replace("running", "trail &lt;run&gt;");
        let activity = parse(&gpx).expect("expected an activity");
        assert_eq!(activity.title.as_deref(), Some("x&y 'z'"));
        assert_eq!(string_prop(&activity, "activity_type"), Some("trail <run>"));
    }

    #[test]
    fn unescaped_free_text_is_taken_literally() {
        for (raw, expected) in [
            ("Spring R&R", "Spring R&R"),
            ("R&B; and more", "R&B; and more"),
            ("so tired <angryface>", "so tired <angryface>"),
            ("a <b>bold</b> ride", "a <b>bold</b> ride"),
            ("line<br/>break", "line<br/>break"),
            ("5 < 6", "5 < 6"),
            ("I <3 this trail", "I <3 this trail"),
            ("5 < 6 & that's \"fine\"", "5 < 6 & that's \"fine\""),
            ("it's a > b", "it's a > b"),
            ("<![CDATA[Tom & Jerry <3]]>", "Tom & Jerry <3"),
        ] {
            let gpx = gpx(&[
                trk(&format!("<name>{raw}</name><desc>{raw}</desc>")),
                trk("<name>next</name>"),
            ]);
            let tracks = parse_all(&gpx);
            assert_eq!(tracks.len(), 2, "{raw}");

            let first = tracks[0].as_ref().unwrap().as_ref().unwrap();
            assert_eq!(first.title.as_deref(), Some(expected), "{raw}");
            assert_eq!(string_prop(first, "description"), Some(expected), "{raw}");
            assert_eq!(first.tracks.0[0].0.len(), 2, "{raw}");

            let second = tracks[1].as_ref().unwrap().as_ref().unwrap();
            assert_eq!(second.title.as_deref(), Some("next"), "{raw}");
        }
    }

    #[test]
    fn junk_in_ignored_fields_is_harmless() {
        let gpx = gpx(&[trk(
            "<name>ok</name><cmt>R&R <oops> 1 < 2</cmt><src>a&b</src>\
             <link href=\"http://example.com\"><text>x</text><type>text/html</type></link>\
             <extensions><name>not the title</name></extensions>",
        )]);
        let activity = parse(&gpx).expect("expected an activity");
        assert_eq!(activity.title.as_deref(), Some("ok"));
        assert!(!activity.properties.contains_key("activity_type"));
        assert_eq!(activity.tracks.0[0].0.len(), 2);
    }

    #[test]
    fn unclosed_free_text_does_not_swallow_the_file() {
        let gpx = gpx(&[
            trk("<name>first</name>"),
            trk("<name>oops"),
            trk("<name>third</name>"),
            // Not closed before the end of its (empty) track either.
            "<trk><desc>oops</trk>".to_owned(),
            "<trk><desc>oops".to_owned(),
            trk("<name>sixth</name>"),
        ]);
        let tracks = parse_all(&gpx);
        assert_eq!(tracks.len(), 6, "every <trk> yields an item");

        let title = |i: usize| tracks[i].as_ref().unwrap().as_ref().unwrap().title.clone();
        assert_eq!(title(0).as_deref(), Some("first"));
        assert!(tracks[1].is_err());
        assert_eq!(title(2).as_deref(), Some("third"));
        assert!(tracks[3].is_err());
        assert!(tracks[4].is_err());
        assert_eq!(title(5).as_deref(), Some("sixth"));
    }

    #[test]
    fn oversized_free_text_fails_the_track() {
        let huge = "x".repeat(MAX_FREE_TEXT + 10);
        let gpx = gpx(&[
            trk(&format!("<name>{huge}</name>")),
            trk("<name>next</name>"),
        ]);
        let tracks = parse_all(&gpx);
        assert_eq!(tracks.len(), 2);
        assert!(tracks[0].is_err());
        assert!(tracks[1].is_ok());
    }

    #[test]
    fn broken_track_fails_alone() {
        let bad_point = r#"<trk><name>bad</name><trkseg>
            <trkpt lat="1.0" lon="2.0"/>
            <trkpt lat="not-a-number" lon="2.001"/>
            <trkpt lat="1.002" lon="2.002"/>
        </trkseg></trk>"#;
        let missing_lon = r#"<trk><trkseg><trkpt lat="1.001"/></trkseg></trk>"#;

        let gpx = gpx(&[
            trk("<name>first</name>"),
            bad_point.to_owned(),
            trk("<name>third</name>"),
            missing_lon.to_owned(),
            trk("<name>fifth</name>"),
        ]);

        let tracks = parse_all(&gpx);
        assert_eq!(tracks.len(), 5, "every <trk> yields an item");

        let title = |i: usize| tracks[i].as_ref().unwrap().as_ref().unwrap().title.clone();
        assert_eq!(title(0).as_deref(), Some("first"));
        assert_eq!(title(2).as_deref(), Some("third"));
        assert_eq!(title(4).as_deref(), Some("fifth"));

        let err = format!("{:#}", tracks[1].as_ref().err().unwrap());
        assert!(err.contains("bad") && err.contains("latitude"), "{err}");
        assert!(tracks[3].is_err());
    }

    #[test]
    fn unclosed_track_fails_alone() {
        let gpx = format!(
            r#"<gpx>{}<trk><name>cut off</name><trkseg><trkpt lat="1" lon="2"/>{}</gpx>"#,
            trk("<name>first</name>"),
            trk("<name>third</name>")
        );
        let tracks = parse_all(&gpx);
        assert_eq!(tracks.len(), 3);
        assert!(tracks[0].is_ok());
        assert!(tracks[1].is_err());
        assert_eq!(
            tracks[2]
                .as_ref()
                .unwrap()
                .as_ref()
                .unwrap()
                .title
                .as_deref(),
            Some("third")
        );
    }

    #[test]
    fn truncated_file_fails_the_last_track() {
        let full = gpx(&[trk("<name>first</name>"), trk("<name>second</name>")]);
        let cut = &full[..full.len() - 40];
        let tracks = parse_all(cut);
        assert_eq!(tracks.len(), 2);
        assert!(tracks[0].is_ok());
        assert!(tracks[1].is_err());
    }

    #[test]
    fn no_track_data_yields_nothing() {
        let gpx = r#"<gpx>
            <metadata><time>2014-10-06T22:20:33Z</time></metadata>
            <wpt lat="1" lon="2"><name>a waypoint</name></wpt>
        </gpx>"#;
        assert!(parse_all(gpx).is_empty());
    }

    #[test]
    fn empty_track_is_skipped() {
        assert!(parse("<gpx><trk><name>x</name><trkseg></trkseg></trk></gpx>").is_none());
    }

    #[test]
    fn virtual_activities_are_skipped() {
        for ty in ["VirtualRide", "virtual_ride"] {
            let gpx = BASIC.replace("running", ty);
            assert!(parse(&gpx).is_none(), "{ty} should be skipped");
        }
    }

    #[test]
    fn self_closing_trackpoints_are_parsed() {
        // Points with no children arrive as `Event::Empty` rather than a
        // Start/End pair.
        let gpx = r#"<gpx><trk><name>x</name><trkseg>
            <trkpt lat="1.0" lon="2.0"/>
            <trkpt lat="1.001" lon="2.001"/>
        </trkseg></trk></gpx>"#;
        let activity = parse(gpx).expect("expected an activity");
        assert_eq!(activity.tracks.0.len(), 1);
        assert_eq!(activity.tracks.0[0].0.len(), 2);
        assert!(activity.start_time.is_none());
    }

    #[test]
    fn multiple_segments_become_multiple_lines() {
        let gpx = r#"<gpx><trk>
          <trkseg>
            <trkpt lat="1.0" lon="2.0"/>
            <trkpt lat="1.001" lon="2.001"/>
          </trkseg>
          <trkseg>
            <trkpt lat="3.0" lon="4.0"/>
            <trkpt lat="3.001" lon="4.001"/>
          </trkseg>
        </trk></gpx>"#;
        let activity = parse(gpx).expect("expected an activity");
        assert_eq!(activity.tracks.0.len(), 2);
    }

    #[test]
    fn namespace_prefixes_are_ignored() {
        let gpx = r#"<g:gpx xmlns:g="http://www.topografix.com/GPX/1/1"><g:trk>
            <g:name>prefixed</g:name>
            <g:trkseg>
                <g:trkpt lat="1.0" lon="2.0"><g:ele>5</g:ele></g:trkpt>
                <g:trkpt lat="1.001" lon="2.001"><g:ele>9</g:ele></g:trkpt>
            </g:trkseg>
        </g:trk></g:gpx>"#;
        let activity = parse(gpx).expect("expected an activity");
        assert_eq!(activity.title.as_deref(), Some("prefixed"));
        assert_eq!(activity.properties["max_elevation"], 9.0);
    }

    #[test]
    fn rubitrack_names_carry_the_activity_type() {
        let rubitrack = |inner: &str| {
            format!(
                r#"<gpx creator="rubiTrack - https://www.rubitrack.com">{}</gpx>"#,
                trk(inner)
            )
        };

        let activity = parse(&rubitrack(
            "<name>Spring R&R ---- Racing</name><desc>9th (of 79)</desc>",
        ))
        .unwrap();
        assert_eq!(activity.title.as_deref(), Some("Spring R&R"));
        assert_eq!(string_prop(&activity, "activity_type"), Some("Racing"));
        assert_eq!(string_prop(&activity, "description"), Some("9th (of 79)"));

        // An explicit <type> wins, and the name is left alone.
        let activity = parse(&rubitrack("<name>A ---- B</name><type>C</type>")).unwrap();
        assert_eq!(activity.title.as_deref(), Some("A ---- B"));
        assert_eq!(string_prop(&activity, "activity_type"), Some("C"));

        // Other creators' names are left alone.
        let activity = parse(&gpx(&[trk("<name>A ---- B</name>")])).unwrap();
        assert_eq!(activity.title.as_deref(), Some("A ---- B"));
        assert!(!activity.properties.contains_key("activity_type"));
    }
}
