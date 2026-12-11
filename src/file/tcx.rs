//! Streaming TCX reader.
//!
//! This is a pull parser, like the GPX one: the file is read one XML event at
//! a time and only the track points are kept. Elements which aren't needed are
//! skipped by counting depth, at any depth, without looking inside them.
//! Nothing recurses and nothing is looked up per element, so a file takes time
//! in proportion to its size whatever shape it is.
//!
//! Only the first `<Activity>` is read, as one activity. The elements used are
//! all found by position, namespace prefixes ignored:
//!
//! ```text
//! (root) > Activities > Activity > Lap > Track > Trackpoint > Time
//!                                                           > AltitudeMeters
//!                                                           > Position > LatitudeDegrees
//!                                                                      > LongitudeDegrees
//! ```
//!
//! Those must be readable (a bad coordinate or time fails the file) and the
//! XML must be well formed. The exception is free text (`<Notes>`, `<Name>`),
//! which is never parsed as XML, same as in GPX.

use std::collections::HashMap;
use std::io::BufRead;

use anyhow::{Context, Result, anyhow, bail};
use geo_types::{LineString, MultiLineString, Point};
use quick_xml::events::{BytesStart, Event};
use time::OffsetDateTime;

use crate::activity::RawActivity;
use crate::activity_type;
use crate::file::xml::{
    FreeText, MAX_DEPTH, Pushback, Utf8, parse_time, read_free_text, resolve_entity,
};
use crate::track_stats::{TrackPoint, TrackStats, time_range};

/// Elements which hold only user-typed text, wherever they appear.
fn is_free_text(tag: &[u8]) -> bool {
    matches!(tag, b"Notes" | b"Name")
}

fn is_track_structure(tag: &[u8]) -> bool {
    matches!(tag, b"Activity" | b"Lap" | b"Track" | b"Trackpoint")
}

/// Longest value (a time or a number) we'll read.
const MAX_VALUE: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq)]
enum State {
    /// Before the root element.
    Start,
    Root,
    Activities,
    Activity,
    Lap,
    Track,
    Trackpoint,
    Time,
    Altitude,
    Position,
    Latitude,
    Longitude,
    /// After the root element.
    End,
}

impl State {
    /// The states whose element holds a value and nothing else.
    fn is_value(self) -> bool {
        matches!(
            self,
            State::Time | State::Altitude | State::Latitude | State::Longitude
        )
    }

    fn element(self) -> &'static str {
        match self {
            State::Time => "Time",
            State::Altitude => "AltitudeMeters",
            State::Latitude => "LatitudeDegrees",
            State::Longitude => "LongitudeDegrees",
            _ => "",
        }
    }
}

#[derive(Default)]
struct PendingPoint {
    time: Option<i64>,
    elevation: Option<f64>,
    position: Option<Point>,
}

#[derive(Default)]
struct PendingPosition {
    lat: Option<f64>,
    lng: Option<f64>,
}

struct TcxMachine {
    state: State,
    /// How many unused elements deep we are below `state`.
    skip: usize,

    seen_activities: bool,
    seen_activity: bool,

    /// Text of the value element being read.
    value: Vec<u8>,
    point: PendingPoint,
    position: PendingPosition,

    /// The `Sport` attribute of the activity being read.
    sport: Option<String>,

    /// Time of the first trackpoint, with or without a position.
    start_time: Option<i64>,
    lines: Vec<LineString>,
    current_line: Vec<Point>,
    points: Vec<TrackPoint>,
}

impl TcxMachine {
    fn new() -> Self {
        Self {
            state: State::Start,
            skip: 0,
            seen_activities: false,
            seen_activity: false,
            value: Vec::new(),
            point: PendingPoint::default(),
            position: PendingPosition::default(),
            sport: None,
            start_time: None,
            lines: Vec::new(),
            current_line: Vec::new(),
            points: Vec::new(),
        }
    }

    fn open(&mut self, tag: &[u8]) -> Result<()> {
        if self.skip > 0 {
            if self.skip >= MAX_DEPTH {
                bail!("elements nested more than {MAX_DEPTH} deep");
            }
            self.skip += 1;
            return Ok(());
        }

        let next = match (self.state, tag) {
            // Whatever it's called.
            (State::Start, _) => Some(State::Root),

            (State::Root, b"Activities") if !self.seen_activities => {
                self.seen_activities = true;
                Some(State::Activities)
            }

            // Only the first activity is read.
            (State::Activities, b"Activity") if !self.seen_activity => {
                self.seen_activity = true;
                Some(State::Activity)
            }

            (State::Activity, b"Lap") => Some(State::Lap),
            (State::Lap, b"Track") => Some(State::Track),

            (State::Track, b"Trackpoint") => {
                self.point = PendingPoint::default();
                Some(State::Trackpoint)
            }

            (State::Trackpoint, b"Time") => Some(State::Time),
            (State::Trackpoint, b"AltitudeMeters") => Some(State::Altitude),
            (State::Trackpoint, b"Position") => {
                self.position = PendingPosition::default();
                Some(State::Position)
            }

            (State::Position, b"LatitudeDegrees") => Some(State::Latitude),
            (State::Position, b"LongitudeDegrees") => Some(State::Longitude),

            (state, _) if state.is_value() => {
                bail!("unexpected element inside <{}>", state.element())
            }

            _ => None,
        };

        match next {
            Some(state) => {
                self.state = state;
                self.value.clear();
            }
            None => self.skip = 1,
        }

        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        if self.skip > 0 {
            self.skip -= 1;
            return Ok(());
        }

        self.state = match self.state {
            State::Start | State::End => self.state,
            State::Root => State::End,
            State::Activities => State::Root,
            State::Activity => State::Activities,
            State::Lap => State::Activity,

            State::Track => {
                let line = std::mem::take(&mut self.current_line);
                if !line.is_empty() {
                    self.lines.push(LineString::from(line));
                }
                State::Lap
            }

            State::Trackpoint => {
                self.end_trackpoint()?;
                State::Track
            }

            State::Time => {
                let time = parse_time(&self.value)
                    .with_context(|| format!("invalid time {:?}", self.value_lossy()))?;
                self.point.time = Some(time.unix_timestamp());
                State::Trackpoint
            }

            State::Altitude => {
                self.point.elevation = Some(self.number().context("invalid altitude")?);
                State::Trackpoint
            }

            State::Position => {
                let PendingPosition { lat, lng } = std::mem::take(&mut self.position);
                self.point.position = Some(Point::new(
                    lng.context("trackpoint missing longitude")?,
                    lat.context("trackpoint missing latitude")?,
                ));
                State::Trackpoint
            }

            State::Latitude => {
                self.position.lat = Some(self.number().context("invalid latitude")?);
                State::Position
            }

            State::Longitude => {
                self.position.lng = Some(self.number().context("invalid longitude")?);
                State::Position
            }
        };

        Ok(())
    }

    fn end_trackpoint(&mut self) -> Result<()> {
        let PendingPoint {
            time,
            elevation,
            position,
        } = std::mem::take(&mut self.point);

        let time = time.context("trackpoint has no <Time>")?;

        // The activity starts with its first trackpoint, whether or not that
        // one has a position.
        self.start_time.get_or_insert(time);

        // No position is normal: a paused GPS, an indoor trainer, etc.
        if let Some(point) = position {
            self.current_line.push(point);
            self.points.push(TrackPoint {
                point,
                elevation,
                timestamp: Some(time),
            });
        }

        Ok(())
    }

    fn text(&mut self, bytes: &[u8]) -> Result<()> {
        if self.skip == 0 && self.state.is_value() {
            if self.value.len() + bytes.len() > MAX_VALUE {
                bail!("<{}> is too long", self.state.element());
            }
            self.value.extend_from_slice(bytes);
        }

        Ok(())
    }

    /// An entity reference (`&name;`) in text.
    fn reference(&mut self, name: &[u8]) -> Result<()> {
        if self.skip > 0 || !self.state.is_value() {
            return Ok(());
        }

        // Values are times and numbers, but `&#49;` is still a way to write 1.
        let resolved = str::from_utf8(name)
            .ok()
            .and_then(resolve_entity)
            .with_context(|| format!("unknown entity in <{}>", self.state.element()))?;
        self.text(resolved.as_bytes())
    }

    fn value_lossy(&self) -> String {
        String::from_utf8_lossy(&self.value).trim().to_owned()
    }

    fn number(&self) -> Result<f64> {
        let text = str::from_utf8(&self.value)?.trim();
        text.parse()
            .map_err(|_| anyhow!("{text:?} is not a number"))
    }

    /// Whether an `<Activity>` opening now would be the one which is read.
    fn at_first_activity(&self, tag: &[u8]) -> bool {
        self.skip == 0
            && self.state == State::Activities
            && !self.seen_activity
            && tag == b"Activity"
    }

    /// Keep the `Sport` attribute if `e` opens the activity which is read.
    /// An unreadable attribute is no reason to fail the file.
    fn read_sport(&mut self, e: &BytesStart) {
        if !self.at_first_activity(e.local_name().as_ref()) {
            return;
        }

        self.sport = e
            .attributes()
            .flatten()
            .find(|attr| attr.key.local_name().as_ref() == b"Sport")
            .and_then(|attr| String::from_utf8(attr.value.into_owned()).ok())
            .filter(|value| value.len() <= MAX_VALUE);
    }

    fn finish(self) -> Result<Option<RawActivity>> {
        let start_time = self
            .start_time
            .map(OffsetDateTime::from_unix_timestamp)
            .transpose()
            .context("TCX start time out of range")?;

        if self.lines.is_empty() {
            return Ok(None);
        }

        let mut properties = HashMap::new();
        if let Some(sport) = self.sport.filter(|s| !s.trim().is_empty()) {
            properties.insert(activity_type::ACTIVITY_TYPE.to_owned(), sport.into());
        }
        TrackStats::from_points(&self.points).merge_into(&mut properties);

        Ok(Some(RawActivity {
            title: None,
            start_time,
            tracks: MultiLineString::new(self.lines),
            point_times: time_range(&self.points),
            properties,
        }))
    }
}

/// Read the first activity of a TCX file.
///
/// - `Ok(Some(_))`: the activity.
/// - `Ok(None)`: nothing to import (no activity, or no trackpoint has a
///   position).
/// - `Err(_)`: the file couldn't be read.
pub fn parse_tcx<R: BufRead>(reader: R) -> Result<Option<RawActivity>> {
    let mut xml = quick_xml::Reader::from_reader(Pushback::new(Utf8::new(reader)));

    // A bare `&` is the one mistake the XML reader can be told to live with.
    // Everything else which makes a file ill-formed is an error.
    xml.config_mut().allow_dangling_amp = true;

    let mut buf = Vec::new();
    let mut text_buf = Vec::new();
    let mut machine = TcxMachine::new();

    loop {
        buf.clear();

        match xml.read_event_into(&mut buf)? {
            Event::Start(e) if is_free_text(e.local_name().as_ref()) => {
                // Not used for anything, so this is only to get past whatever
                // was typed in there.
                match read_free_text(
                    xml.get_mut(),
                    e.name().as_ref(),
                    &mut text_buf,
                    is_track_structure,
                )? {
                    // The closing tag is up next. Count the element as a
                    // skipped one so that it balances.
                    FreeText::Closed => machine.open(b"")?,
                    FreeText::Unclosed | FreeText::Eof => {
                        bail!(
                            "<{}> was not closed",
                            String::from_utf8_lossy(e.name().as_ref())
                        )
                    }
                    FreeText::TooLong => {
                        bail!(
                            "<{}> is too long",
                            String::from_utf8_lossy(e.name().as_ref())
                        )
                    }
                }
            }

            Event::Start(e) => {
                machine.read_sport(&e);
                machine.open(e.local_name().as_ref())?
            }
            Event::Empty(e) => {
                machine.read_sport(&e);
                machine.open(e.local_name().as_ref())?;
                machine.close()?;
            }
            Event::End(_) => machine.close()?,

            Event::Text(t) => machine.text(&t)?,
            Event::CData(t) => machine.text(&t)?,
            Event::GeneralRef(r) => machine.reference(&r)?,

            Event::Eof => break,

            // Comments, processing instructions, and the DOCTYPE. Nothing a
            // DOCTYPE declares is ever read, expanded, or fetched.
            _ => {}
        }
    }

    match machine.state {
        State::End => {}
        State::Start => bail!("no XML element found"),
        _ => bail!("file ends inside an element"),
    }

    machine.finish()
}

#[cfg(test)]
mod tests {
    use time::format_description::well_known::Rfc3339;

    use super::*;
    use crate::file::xml::hostile::{self, Rng, timed};

    fn parse(tcx: &str) -> Option<RawActivity> {
        parse_tcx(tcx.as_bytes()).expect("parse should not error")
    }

    fn error(tcx: &str) -> String {
        match parse_tcx(tcx.as_bytes()) {
            Err(err) => format!("{err:#}"),
            Ok(_) => panic!("expected an error"),
        }
    }

    fn point_counts(activity: &RawActivity) -> Vec<usize> {
        activity.tracks.0.iter().map(|line| line.0.len()).collect()
    }

    fn time(text: &str) -> OffsetDateTime {
        OffsetDateTime::parse(text, &Rfc3339).unwrap()
    }

    const BASIC: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<TrainingCenterDatabase xmlns="http://www.garmin.com/xmlschemas/TrainingCenterDatabase/v2">
  <Activities>
    <Activity Sport="Biking">
      <Id>2026-01-02T09:00:00Z</Id>
      <Lap StartTime="2026-01-02T10:00:00Z">
        <TotalTimeSeconds>300</TotalTimeSeconds>
        <DistanceMeters>2500</DistanceMeters>
        <AverageHeartRateBpm><Value>140</Value></AverageHeartRateBpm>
        <Track>
          <Trackpoint>
            <Time>2026-01-02T10:00:00Z</Time>
            <Position><LatitudeDegrees>42.0001</LatitudeDegrees><LongitudeDegrees>-71.0001</LongitudeDegrees></Position>
            <AltitudeMeters>10.0</AltitudeMeters>
            <HeartRateBpm><Value>138</Value></HeartRateBpm>
          </Trackpoint>
          <Trackpoint>
            <Time>2026-01-02T10:02:30Z</Time>
            <Position><LatitudeDegrees>42.0005</LatitudeDegrees><LongitudeDegrees>-71.0005</LongitudeDegrees></Position>
            <AltitudeMeters>15.0</AltitudeMeters>
          </Trackpoint>
          <Trackpoint>
            <Time>2026-01-02T10:05:00Z</Time>
            <Position><LatitudeDegrees>42.0009</LatitudeDegrees><LongitudeDegrees>-71.0009</LongitudeDegrees></Position>
            <AltitudeMeters>13.0</AltitudeMeters>
          </Trackpoint>
        </Track>
      </Lap>
    </Activity>
  </Activities>
</TrainingCenterDatabase>"#;

    /// A trackpoint `n` minutes and a short way along.
    fn trackpoint(n: u32) -> String {
        format!(
            "<Trackpoint><Time>2020-01-01T00:{n:02}:00Z</Time>{}</Trackpoint>",
            position(&format!("1.{n:03}"), &format!("2.{n:03}"))
        )
    }

    fn position(lat: &str, lng: &str) -> String {
        format!(
            "<Position><LatitudeDegrees>{lat}</LatitudeDegrees>\
             <LongitudeDegrees>{lng}</LongitudeDegrees></Position>"
        )
    }

    /// A track with two made-up points.
    fn track() -> String {
        format!("<Track>{}{}</Track>", trackpoint(0), trackpoint(1))
    }

    fn lap(inner: &str) -> String {
        format!("<Lap StartTime=\"2020-01-01T00:00:00Z\">{inner}</Lap>")
    }

    fn activity(inner: &str) -> String {
        format!("<Activity Sport=\"Running\"><Id>x</Id>{inner}</Activity>")
    }

    fn tcx(activities: &str) -> String {
        format!(
            "<TrainingCenterDatabase><Activities>{activities}</Activities></TrainingCenterDatabase>"
        )
    }

    /// A whole file around the content of one `<Trackpoint>`.
    fn tcx_with_point(inner: &str) -> String {
        let point = format!("<Trackpoint>{inner}</Trackpoint>");
        tcx(&activity(&lap(&format!("<Track>{point}</Track>"))))
    }

    const TIME: &str = "<Time>2020-01-01T00:00:00Z</Time>";

    #[test]
    fn parses_basic_activity() {
        let activity = parse(BASIC).expect("expected an activity");

        // TCX has no track name.
        assert!(activity.title.is_none());

        // The start is the first trackpoint. Not <Id>, and not the lap's
        // StartTime.
        assert_eq!(activity.start_time, Some(time("2026-01-02T10:00:00Z")));

        assert_eq!(point_counts(&activity), [3], "one track => one line");

        // Coordinates are stored as (lng, lat).
        let line = &activity.tracks.0[0];
        assert_eq!(line.0[0].x, -71.0001);
        assert_eq!(line.0[0].y, 42.0001);
    }

    #[test]
    fn properties_are_the_stats_and_the_sport() {
        let activity = parse(BASIC).expect("expected an activity");

        // Nothing is taken from the file's own summary fields. The Sport
        // attribute becomes the activity type, as the file spells it.
        assert_eq!(activity.properties["activity_type"], "Biking");

        const STATS: [&str; 10] = [
            "activity_type",
            "average_speed",
            "elapsed_time",
            "elevation_gain",
            "elevation_loss",
            "max_elevation",
            "max_speed",
            "min_elevation",
            "moving_time",
            "total_distance",
        ];
        assert!(activity.properties.contains_key("total_distance"));
        for key in activity.properties.keys() {
            assert!(STATS.contains(&key.as_str()), "{key}");
        }

        // The parser itself doesn't skip virtual activities.
        let virtual_ride = BASIC.replace(r#"Sport="Biking""#, r#"Sport="VirtualRide""#);
        assert!(parse(&virtual_ride).is_some());

        // A blank Sport is no type at all.
        let blank = BASIC.replace(r#"Sport="Biking""#, r#"Sport=" ""#);
        let blank = parse(&blank).expect("expected an activity");
        assert!(!blank.properties.contains_key("activity_type"));
    }

    #[test]
    fn altitude_feeds_elevation_stats() {
        let activity = parse(BASIC).expect("expected an activity");
        let prop = |key: &str| activity.properties.get(key).and_then(|v| v.as_f64());
        assert_eq!(prop("min_elevation"), Some(10.0));
        assert_eq!(prop("max_elevation"), Some(15.0));
        assert_eq!(prop("elevation_gain"), Some(5.0));
        assert_eq!(
            activity
                .properties
                .get("elapsed_time")
                .and_then(|v| v.as_i64()),
            Some(300)
        );
    }

    #[test]
    fn trackpoints_without_position_are_dropped() {
        // Indoor-trainer style samples: time + heart rate, but no <Position>.
        let tcx = r#"<TrainingCenterDatabase><Activities><Activity Sport="Biking">
          <Id>2022-06-02T16:22:25Z</Id>
          <Lap><Track>
            <Trackpoint>
              <Time>2022-06-02T16:22:25Z</Time>
              <HeartRateBpm><Value>93</Value></HeartRateBpm>
            </Trackpoint>
            <Trackpoint>
              <Time>2022-06-02T16:22:26Z</Time>
              <HeartRateBpm><Value>94</Value></HeartRateBpm>
            </Trackpoint>
          </Track></Lap>
        </Activity></Activities></TrainingCenterDatabase>"#;
        assert!(parse(tcx).is_none());
    }

    #[test]
    fn points_without_position_do_not_split_the_line() {
        let no_position = format!("<Trackpoint>{TIME}</Trackpoint>");
        let track = format!(
            "<Track>{}{no_position}{}{no_position}</Track>",
            trackpoint(1),
            trackpoint(2)
        );
        let activity = parse(&tcx(&activity(&lap(&track)))).unwrap();
        assert_eq!(point_counts(&activity), [2]);
    }

    #[test]
    fn start_time_is_the_first_trackpoint_even_without_a_position() {
        let first = "<Trackpoint><Time>2019-12-31T23:00:00+01:00</Time></Trackpoint>";
        let track = format!("<Track>{first}{}</Track>", trackpoint(5));
        let activity = parse(&tcx(&activity(&lap(&track)))).unwrap();
        assert_eq!(activity.start_time, Some(time("2019-12-31T22:00:00Z")));
        assert_eq!(point_counts(&activity), [1]);
    }

    #[test]
    fn single_point_track_is_kept() {
        // Nothing gets drawn for one point, but it is still an activity.
        let activity = parse(&tcx_with_point(&format!(
            "{TIME}{}",
            position("1.0", "2.0")
        )));
        assert_eq!(point_counts(&activity.unwrap()), [1]);
    }

    #[test]
    fn every_track_of_every_lap_is_a_line() {
        let laps = format!(
            "{}{}{}",
            lap(&track()),
            lap(&format!("{}<Track></Track>{}", track(), track())),
            lap("")
        );
        let activity = parse(&tcx(&activity(&laps))).unwrap();
        assert_eq!(point_counts(&activity), [2, 2, 2]);
    }

    #[test]
    fn only_the_first_activity_is_read() {
        let first = activity(&lap(&track()));
        let second = activity(&lap(&format!(
            "<Track>{}{}{}</Track>",
            trackpoint(7),
            trackpoint(8),
            trackpoint(9)
        )));
        // Not even looked at, so what's wrong with it doesn't matter.
        let third = activity(&lap(&format!(
            "<Track><Trackpoint>{}</Trackpoint></Track>",
            position("x", "y")
        )));

        let activity = parse(&tcx(&format!("{first}{second}{third}"))).unwrap();
        assert_eq!(point_counts(&activity), [2]);
        assert_eq!(activity.start_time, Some(time("2020-01-01T00:00:00Z")));

        // An empty first activity doesn't make the second one the first.
        let empty = "<Activity Sport=\"Other\"/>";
        assert!(parse(&tcx(&format!("{empty}{first}"))).is_none());
    }

    #[test]
    fn elements_are_found_by_position_only() {
        // Courses have tracks too, and extensions can hold anything.
        let course = format!(
            "<Courses><Course><Name>c</Name>{}</Course></Courses>",
            track()
        );
        let stray = format!(
            "<TrainingCenterDatabase>{}{course}<Activities><Folder>{}</Folder>\
             <MultiSportSession>{}</MultiSportSession></Activities></TrainingCenterDatabase>",
            track(),
            activity(&lap(&track())),
            activity(&lap(&track())),
        );
        assert!(parse(&stray).is_none());

        let extensions = format!(
            "{TIME}{}<Extensions><Time>bogus</Time><Position><LatitudeDegrees>9</LatitudeDegrees>\
             </Position><AltitudeMeters>x</AltitudeMeters><Trackpoint/></Extensions>",
            position("1.5", "2.5")
        );
        let activity = parse(&tcx_with_point(&extensions)).unwrap();
        assert_eq!(activity.tracks.0[0].0[0].y, 1.5);

        // The root can be called anything.
        let renamed = BASIC.replace("TrainingCenterDatabase", "Tcx");
        assert_eq!(point_counts(&parse(&renamed).unwrap()), [3]);
    }

    #[test]
    fn namespace_prefixes_are_ignored() {
        let prefixed = BASIC
            .replace("xmlns=", "xmlns:tcx=")
            .replace("</", "</tcx:")
            .replace("<T", "<tcx:T")
            .replace("<A", "<tcx:A")
            .replace("<L", "<tcx:L")
            .replace("<P", "<tcx:P")
            .replace("<I", "<tcx:I")
            .replace("<D", "<tcx:D")
            .replace("<H", "<tcx:H")
            .replace("<V", "<tcx:V");
        assert!(prefixed.contains("<tcx:Trackpoint>") && prefixed.contains("</tcx:Time>"));

        let activity = parse(&prefixed).expect("expected an activity");
        assert_eq!(point_counts(&activity), [3]);

        // The usual extensions, with a prefix and with a default namespace.
        let extensions = format!(
            "{TIME}{}<Extensions><ns3:TPX xmlns:ns3=\"urn:x\"><ns3:Speed>1.5</ns3:Speed>\
             <ns3:Watts>100</ns3:Watts></ns3:TPX><TPX xmlns=\"urn:x\"><Speed>8.2</Speed></TPX>\
             </Extensions>",
            position("1.0", "2.0")
        );
        assert!(parse(&tcx_with_point(&extensions)).is_some());
    }

    #[test]
    fn element_names_are_case_sensitive() {
        for name in ["Activities", "Activity", "Lap", "Track", "Trackpoint"] {
            let lower = BASIC.replace(name, &name.to_lowercase());
            let upper = BASIC.replace(name, &name.to_uppercase());
            assert!(parse(&lower).is_none(), "{name}");
            assert!(parse(&upper).is_none(), "{name}");
        }

        // A point without a position is no point, and one without a time is
        // an error.
        assert!(parse(&BASIC.replace("Position", "position")).is_none());
        assert!(error(&BASIC.replace("Time>", "time>")).contains("no <Time>"));
    }

    #[test]
    fn values_can_be_written_the_long_way() {
        let point = format!(
            "<Time>\n  <![CDATA[2020-01-01T00:00]]><!-- c -->:0&#48;Z\n</Time>\
             <AltitudeMeters> 1<?pi?>2.5 </AltitudeMeters>{}",
            position("<![CDATA[ 1.5 ]]>", "&#x32;.5e0")
        );
        // Twice, as elevation stats need two points.
        let track = format!(
            "<Track><Trackpoint>{point}</Trackpoint><Trackpoint>{point}</Trackpoint></Track>"
        );
        let activity = parse(&tcx(&activity(&lap(&track)))).unwrap();
        assert_eq!(activity.start_time, Some(time("2020-01-01T00:00:00Z")));
        assert_eq!(activity.tracks.0[0].0[0], (2.5, 1.5).into());

        let max_elevation = activity.properties.get("max_elevation");
        assert_eq!(max_elevation.and_then(|v| v.as_f64()), Some(12.5));
    }

    #[test]
    fn times_are_read_leniently() {
        for (text, expected) in [
            ("2020-01-01T00:00:00Z", "2020-01-01T00:00:00Z"),
            // Whole seconds are all that is kept.
            ("2020-01-01T00:00:00.999Z", "2020-01-01T00:00:00Z"),
            ("2020-01-01T01:00:00+01:00", "2020-01-01T00:00:00Z"),
            ("2020-01-01T01:00:00+0100", "2020-01-01T00:00:00Z"),
            ("2020-01-01T00:00:00", "2020-01-01T00:00:00Z"),
        ] {
            let point = format!("<Time>{text}</Time>{}", position("1.0", "2.0"));
            let activity = parse(&tcx_with_point(&point)).unwrap();
            assert_eq!(activity.start_time, Some(time(expected)), "{text}");
        }
    }

    #[test]
    fn missing_or_malformed_times_are_errors() {
        let position = position("1.0", "2.0");

        assert!(error(&tcx_with_point(&position)).contains("no <Time>"));
        // Whether or not the point would have been used.
        assert!(error(&tcx_with_point("")).contains("no <Time>"));

        for text in [
            "",
            "soon",
            "2020-01-01",
            "00:00:00Z",
            "2020-13-01T00:00:00Z",
            "2020-01-01T00:00:00Zjunk",
            "1577836800",
            "+20000-01-01T00:00:00Z",
            "\u{feff}",
        ] {
            let point = format!("<Time>{text}</Time>{position}");
            assert!(
                error(&tcx_with_point(&point)).contains("invalid time"),
                "{text}"
            );
        }

        let nested = format!("<Time><When>2020-01-01T00:00:00Z</When></Time>{position}");
        assert!(error(&tcx_with_point(&nested)).contains("unexpected element"));

        let long = format!("<Time>{}</Time>{position}", "0".repeat(MAX_VALUE + 1));
        assert!(error(&tcx_with_point(&long)).contains("too long"));
    }

    #[test]
    fn out_of_range_start_time_is_an_error() {
        // A fine RFC 3339 time, which is in year 10000 once in UTC.
        let late = "<Time>9999-12-31T23:59:59-23:00</Time>";
        let point = format!("{late}{}", position("1.0", "2.0"));
        assert!(error(&tcx_with_point(&point)).contains("out of range"));

        // Even if nothing would have been imported.
        assert!(error(&tcx_with_point(late)).contains("out of range"));
    }

    #[test]
    fn missing_or_malformed_coordinates_are_errors() {
        for (lat, lng) in [
            ("nope", "2.0"),
            ("1.0", "nope"),
            ("", "2.0"),
            ("1,5", "2.0"),
            ("1.0 N", "2.0"),
            ("0x10", "2.0"),
            ("1.0", "\u{661}"),
        ] {
            let point = format!("{TIME}{}", position(lat, lng));
            let err = error(&tcx_with_point(&point));
            assert!(err.contains("invalid l"), "{lat} {lng}: {err}");
        }

        for inner in [
            "",
            "<LatitudeDegrees>1.0</LatitudeDegrees>",
            "<LongitudeDegrees>2.0</LongitudeDegrees>",
            "<latitudedegrees>1.0</latitudedegrees><LongitudeDegrees>2.0</LongitudeDegrees>",
        ] {
            let point = format!("{TIME}<Position>{inner}</Position>");
            assert!(
                error(&tcx_with_point(&point)).contains("missing l"),
                "{inner}"
            );
        }
        assert!(error(&tcx_with_point(&format!("{TIME}<Position/>"))).contains("missing l"));

        // The file is rejected as a whole, wherever the bad point is.
        let track = format!(
            "<Track>{}<Trackpoint>{TIME}{}</Trackpoint></Track>",
            trackpoint(1),
            position("1.0", "east")
        );
        let laps = format!("{}{}", lap(&self::track()), lap(&track));
        assert!(error(&tcx(&activity(&laps))).contains("invalid longitude"));

        let altitude = format!(
            "{TIME}{}<AltitudeMeters>high</AltitudeMeters>",
            position("1", "2")
        );
        assert!(error(&tcx_with_point(&altitude)).contains("invalid altitude"));
        let altitude = format!("{TIME}{}<AltitudeMeters/>", position("1", "2"));
        assert!(error(&tcx_with_point(&altitude)).contains("invalid altitude"));
    }

    #[test]
    fn no_trackpoints_is_not_an_activity() {
        for inner in [
            String::new(),
            "<Activities/>".to_owned(),
            "<Activities></Activities>".to_owned(),
            format!("<Activities>{}</Activities>", activity("")),
            format!("<Activities>{}</Activities>", activity(&lap(""))),
            format!("<Activities>{}</Activities>", activity(&lap("<Track/>"))),
            format!(
                "<Activities>{}</Activities>",
                activity(&lap("<Track></Track>"))
            ),
        ] {
            let tcx = format!("<TrainingCenterDatabase>{inner}</TrainingCenterDatabase>");
            assert!(parse(&tcx).is_none(), "{inner}");
        }
        assert!(parse("<TrainingCenterDatabase/>").is_none());
    }

    #[test]
    fn free_text_is_not_parsed() {
        for raw in [
            "Spring R&R",
            "R&B; and more",
            "so tired <angryface>",
            "a <b>bold</b> ride",
            "I <3 this trail",
            "5 < 6 & that's \"fine\"",
            "it's a > b",
            "<![CDATA[Tom & Jerry <3]]>",
            "&undeclared; &#xFFFFFFFF;",
            "<Time>not a time</Time>",
        ] {
            let inner = format!(
                "<Notes>{raw}</Notes>{}<Creator><Name>{raw}</Name></Creator>",
                lap(&format!("<Notes>{raw}</Notes>{}", track()))
            );
            let activity = parse(&tcx(&activity(&inner))).expect(raw);
            assert_eq!(point_counts(&activity), [2], "{raw}");
        }

        // A bare ampersand is fine anywhere it doesn't matter.
        let unit = format!("<Creator><UnitId>R&D</UnitId></Creator>{}", lap(&track()));
        assert!(parse(&tcx(&activity(&unit))).is_some());
    }

    #[test]
    fn unclosed_free_text_is_an_error() {
        // Runs into the first lap instead of swallowing it.
        let unclosed = format!("<Notes>oops{}", lap(&track()));
        assert!(error(&tcx(&activity(&unclosed))).contains("<Notes> was not closed"));

        let at_end = "<TrainingCenterDatabase><Author><Name>oops";
        assert!(error(at_end).contains("<Name> was not closed"));

        let huge = format!("<Notes>{}</Notes>", "x".repeat((1 << 20) + 1));
        assert!(error(&tcx(&activity(&huge))).contains("<Notes> is too long"));
    }

    #[test]
    fn ill_formed_files_are_errors() {
        let good = tcx(&activity(&lap(&track())));
        assert!(parse(&good).is_some());

        for (from, to) in [
            ("</Track>", "</Trak>"),
            ("</Track>", ""),
            ("</Lap>", "</Lap></Lap>"),
            ("</TrainingCenterDatabase>", ""),
            ("</TrainingCenterDatabase>", "</TrainingCenterDatabase"),
            ("<Track>", "<Track"),
            ("<Track>", "<!-- <Track>"),
            ("<Track>", "<![CDATA[<Track>"),
        ] {
            assert!(good.contains(from));
            let bad = good.replacen(from, to, 1);
            assert!(parse_tcx(bad.as_bytes()).is_err(), "{from:?} => {to:?}");
        }

        for not_xml in ["", " ", "\n\n", "not xml", "\u{feff}", "{\"json\": true}"] {
            assert!(error(not_xml).contains("no XML element"), "{not_xml:?}");
        }
    }

    #[test]
    fn every_truncation_is_an_error() {
        // A file cut short is never taken for a shorter activity.
        let whole = BASIC.as_bytes();
        for len in 0..whole.len() {
            assert!(parse_tcx(&whole[..len]).is_err(), "cut at {len}");
        }
        assert!(parse_tcx(whole).is_ok());

        // Same when the file isn't even valid up to there.
        let lossy = String::from_utf8_lossy(&whole[..whole.len() / 2]).into_owned();
        for junk in [
            "<",
            "</",
            "<!",
            "<!-",
            "<![CDATA[",
            "&",
            "&#",
            "<?",
            "\"",
            "\0",
        ] {
            assert!(
                parse_tcx(format!("{lossy}{junk}").as_bytes()).is_err(),
                "{junk}"
            );
        }
    }

    #[test]
    fn surroundings_of_the_root_are_ignored() {
        let padded = format!(
            "\u{feff}   \n<?xml version=\"1.0\"?>\n<!-- hi --><?pi?>{}\n<!-- bye -->\n  ",
            tcx(&activity(&lap(&track())))
        );
        assert_eq!(point_counts(&parse(&padded).unwrap()), [2]);

        // Not XML any more, but the activity was complete.
        let trailing = format!("{}<Again/>junk", tcx(&activity(&lap(&track()))));
        assert_eq!(point_counts(&parse(&trailing).unwrap()), [2]);
    }

    #[test]
    fn utf16_is_read() {
        let utf8 = parse(BASIC).unwrap();
        let units = || {
            BASIC
                .replace("UTF-8", "UTF-16")
                .encode_utf16()
                .collect::<Vec<_>>()
        };

        let le: Vec<u8> = [0xFF, 0xFE]
            .into_iter()
            .chain(units().into_iter().flat_map(u16::to_le_bytes))
            .collect();
        let be: Vec<u8> = [0xFE, 0xFF]
            .into_iter()
            .chain(units().into_iter().flat_map(u16::to_be_bytes))
            .collect();

        for bytes in [le, be] {
            let activity = parse_tcx(&bytes[..]).unwrap().unwrap();
            assert_eq!(activity.tracks, utf8.tracks);
            assert_eq!(activity.start_time, utf8.start_time);
            assert_eq!(activity.properties, utf8.properties);

            // Cut in the middle of a code unit.
            assert!(parse_tcx(&bytes[..bytes.len() - 1]).is_err());
            assert!(parse_tcx(&bytes[..bytes.len() / 2 + 1]).is_err());
        }

        // Without a byte order mark it isn't recognized, and is an error
        // rather than an empty file.
        let no_bom: Vec<u8> = units().into_iter().flat_map(u16::to_le_bytes).collect();
        assert!(parse_tcx(&no_bom[..]).is_err());
    }

    #[test]
    fn invalid_utf8_does_not_panic() {
        let good = tcx(&activity(&format!(
            "<Notes>caf\u{1}</Notes><Unit>\u{1}</Unit>{}",
            lap(&track())
        )));

        // Latin-1 text where nothing is read: fine.
        let latin1: Vec<u8> = good
            .bytes()
            .map(|b| if b == 1 { 0xE9 } else { b })
            .collect();
        assert!(parse_tcx(&latin1[..]).unwrap().is_some());

        // In a name: just another unknown element (the end tag has it too).
        let name: Vec<u8> = good
            .replace("Unit", "Un\u{2}t")
            .bytes()
            .map(|b| if b == 2 { 0xFF } else { b })
            .collect();
        assert!(parse_tcx(&name[..]).unwrap().is_some());

        // In a value: not a number.
        for value in [
            &b"\xFF"[..],
            b"1.0\xC3",
            b"\xF0\x9F",
            b"\xC0\x80",
            b"\xED\xA0\x80",
        ] {
            let point = format!("{TIME}{}", position("\u{1}", "2.0"));
            let bytes: Vec<u8> = tcx_with_point(&point)
                .bytes()
                .flat_map(|b| if b == 1 { value.to_vec() } else { vec![b] })
                .collect();
            assert!(parse_tcx(&bytes[..]).is_err());
        }
    }

    #[test]
    fn nesting_is_limited() {
        let nest = |depth: usize| {
            let extensions = format!(
                "<Extensions>{}{}</Extensions>",
                "<a>".repeat(depth),
                "</a>".repeat(depth)
            );
            tcx_with_point(&format!("{TIME}{}{extensions}", position("1.0", "2.0")))
        };

        // <Extensions> is the first skipped element.
        assert!(parse(&nest(MAX_DEPTH - 1)).is_some());
        assert!(error(&nest(MAX_DEPTH)).contains("nested more than"));

        // Self-closing elements and free text count too.
        let open = "<a>".repeat(MAX_DEPTH);
        assert!(error(&format!("<T><Courses>{open}<b/>")).contains("nested more than"));
        assert!(error(&format!("<T><Courses>{open}<Name>x</Name>")).contains("nested more than"));
    }

    #[test]
    fn entities_are_never_expanded() {
        let doctype =
            "<!DOCTYPE t [<!ENTITY one \"1.0\"><!ENTITY ext SYSTEM \"file:///etc/hostname\">]>";

        // Declared or not, an entity in a value is an error.
        let point = format!("{TIME}{}", position("&one;", "2.0"));
        let err = error(&format!("{doctype}{}", tcx_with_point(&point)));
        assert!(err.contains("unknown entity"), "{err}");

        // Anywhere else it is skipped along with the element it is in.
        let inner = format!(
            "<Notes>&one; &ext;</Notes><Training>&ext;</Training>{}",
            lap(&track())
        );
        let activity = parse(&format!("{doctype}{}", tcx(&activity(&inner)))).unwrap();
        assert_eq!(point_counts(&activity), [2]);

        // The five XML has built in aren't numbers either.
        let point = format!("{TIME}{}", position("1&amp;0", "2.0"));
        assert!(error(&tcx_with_point(&point)).contains("invalid latitude"));
    }

    #[test]
    fn hostile_shapes_are_handled_in_linear_time() {
        for (name, input) in hostile::shapes("TrainingCenterDatabase", "Notes") {
            // Whatever the result is, it comes back promptly.
            let result = timed(name, || parse_tcx(&input[..]));
            assert!(!matches!(result, Ok(Some(_))), "{name}");
        }
    }

    #[test]
    fn hostile_shapes_inside_an_activity_do_not_hide_it() {
        // The shapes which are well-formed XML, wrapped so that each sits
        // where real files have their extensions.
        let mut seen = 0;
        for (name, input) in hostile::shapes("Extensions", "Name") {
            let Ok(shape) = String::from_utf8(input) else {
                continue;
            };
            let Some(extensions) = shape.find("<Extensions").map(|at| &shape[at..]) else {
                continue;
            };

            let inner = format!("{extensions}{}", lap(&track()));
            let tcx = tcx(&activity(&inner));
            match timed(name, || parse_tcx(tcx.as_bytes())) {
                Ok(activity) => {
                    assert_eq!(point_counts(&activity.unwrap()), [2], "{name}");
                    seen += 1;
                }
                Err(_) => continue,
            }
        }
        assert!(seen >= 12, "only {seen} shapes were readable");
    }

    #[test]
    fn large_files_take_linear_time() {
        // ~3 MB, 30000 points.
        let mut track = String::from("<Track>");
        for i in 0..30_000 {
            track.push_str(&format!(
                "<Trackpoint><Time>2020-01-01T00:00:00Z</Time>{}\
                 <AltitudeMeters>100.5</AltitudeMeters><DistanceMeters>12.5</DistanceMeters>\
                 <HeartRateBpm><Value>120</Value></HeartRateBpm></Trackpoint>",
                position(&format!("{}", 10.0 + f64::from(i) * 1e-5), "20.0")
            ));
        }
        track.push_str("</Track>");
        let tcx = tcx(&activity(&lap(&track)));

        let activity = timed("30000 points", || parse_tcx(tcx.as_bytes()));
        assert_eq!(point_counts(&activity.unwrap().unwrap()), [30_000]);
    }

    #[test]
    fn mutated_files_never_panic() {
        let sources = [
            BASIC.to_owned(),
            tcx(&activity(&format!(
                "<Notes>R&R <3</Notes>{}{}",
                lap(&track()),
                lap(&track())
            ))),
        ];

        let mut rng = Rng(0x2545_F491_4F6C_DD1D);
        let (mut read, mut failed) = (0, 0);
        for source in &sources {
            for _ in 0..4000 {
                let input = hostile::mutate(source.as_bytes(), &mut rng);
                match parse_tcx(&input[..]) {
                    Ok(_) => read += 1,
                    Err(_) => failed += 1,
                }
            }
        }

        // Not all one or the other, or the mutations aren't doing much.
        assert!(read > 100 && failed > 100, "{read} read, {failed} failed");
    }
}
