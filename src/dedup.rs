//! Spotting the same activity imported twice.
//!
//! An activity is identified by its `activities.file` key, so the same ride
//! under another path, file name, or source would otherwise be stored and
//! drawn twice. [`content_hash`] gives every activity a second identity, made
//! from the points themselves.
//!
//! That catches copies. A [`Signature`] is for the looser case of one
//! recording which reached us through two programs, and no longer has quite
//! the same points.

use geo::{Distance, Haversine};
use geo_types::{Coord, MultiLineString, Point};
use sha2::{Digest, Sha256};

use crate::activity::MAX_POINT_DISTANCE;

/// How an activity was found to be a duplicate of another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchKind {
    /// The same [`content_hash`].
    Content,
    /// Signatures which are near each other (see [`Signature::is_near`]).
    Near,
}

impl MatchKind {
    /// As stored in `duplicate_activities.kind`.
    pub fn as_str(&self) -> &'static str {
        match self {
            MatchKind::Content => "content",
            MatchKind::Near => "near",
        }
    }
}

/// Version of the scheme, stored in front of every hash. Hashes of different
/// versions never compare equal, so a change to the scheme can't cause false
/// matches. It only means older rows aren't matched until they're re-imported.
const HASH_VERSION: &str = "v1";

/// Coordinates are rounded to this many units per degree before hashing: 6
/// decimal places, about 0.11 m of latitude.
const HASH_SCALE: f64 = 1e6;

/// Hash of the points of an activity, as `v1:` and 32 hex digits.
///
/// What goes in, in order, for each line (a GPX `<trkseg>`, a TCX `<Track>`)
/// which has any points:
///
/// 1. The number of points, as a little-endian `u64`.
/// 2. Each point as two little-endian `i64`: longitude, then latitude, in
///    millionths of a degree, rounded to nearest.
///
/// The result is the first 128 bits of the SHA-256 of that.
///
/// Only coordinates count, since they're all the heatmap draws. Timestamps
/// and elevation are left out: sources disagree on them (a Strava polyline
/// has neither, exporters resample elevation), and two recordings with the
/// same thousands of positions to within 0.1 m are the same recording.
///
/// Where lines begin and end does count, because no line is drawn across a
/// gap. The count in front of each line makes the split unambiguous.
///
/// The hash is taken from the points as parsed, before trimming and clipping,
/// so it doesn't depend on `trim_dist`, `zoom_levels`, or `tile_extent`.
///
/// Rounding makes the hash independent of how a number was written
/// (`13.4`, `13.400000`) and of float noise from unit conversion. It doesn't
/// make it tolerant of real differences, however small: two values 1e-9
/// degrees apart can sit either side of a rounding boundary, and one such
/// point changes the hash. The same ride exported by two programs with
/// different precision therefore usually hashes differently.
///
/// SHA-256 is far stronger than deduplication needs. It's used so that
/// nobody can craft a different track which collides with, and so
/// suppresses, somebody else's activity.
///
/// `None` if there are fewer than two distinct points. Such an activity draws
/// nothing, and a stationary GPS can give two unrelated recordings the same
/// single position.
pub fn content_hash(tracks: &MultiLineString) -> Option<String> {
    let mut hasher = Sha256::new();
    let mut first = None;
    let mut distinct = false;

    // Hashed a line at a time, which is a good deal faster than a point at
    // a time.
    let mut bytes = Vec::new();

    for line in tracks.iter().filter(|line| !line.0.is_empty()) {
        bytes.clear();
        bytes.extend_from_slice(&(line.0.len() as u64).to_le_bytes());

        for coord in line.coords() {
            let point = (quantize(coord.x), quantize(coord.y));
            bytes.extend_from_slice(&point.0.to_le_bytes());
            bytes.extend_from_slice(&point.1.to_le_bytes());

            match first {
                None => first = Some(point),
                Some(first) => distinct |= first != point,
            }
        }

        hasher.update(&bytes);
    }

    if !distinct {
        return None;
    }

    let digest = hasher.finalize();
    let mut hash = String::with_capacity(HASH_VERSION.len() + 1 + 32);
    hash.push_str(HASH_VERSION);
    hash.push(':');
    for byte in &digest[..16] {
        hash.push_str(&format!("{byte:02x}"));
    }
    Some(hash)
}

/// Never panics: `as` saturates out of range values and turns NaN into 0.
fn quantize(degrees: f64) -> i64 {
    (degrees * HASH_SCALE).round() as i64
}

/// First byte of every stored signature. As with hashes, signatures of
/// different versions never match.
const SIGNATURE_VERSION: u8 = 1;

/// Where along its length a signature samples a track: the start, the
/// quarters, and the end.
const SAMPLES: usize = 5;

const SIGNATURE_LEN: usize = 1 + 8 + 8 + 8 + SAMPLES * 16;

/// The first and the last points must each have been recorded within this
/// many seconds of the other activity's.
const NEAR_TIME_SECS: i64 = 2;

/// The first points must be within this many meters of each other.
const NEAR_START_METERS: f64 = 5.0;

/// The last points must be within this many meters of each other. Looser
/// than the start, because an exporter which drops the final point moves the
/// end by a second of travel.
const NEAR_END_METERS: f64 = 25.0;

/// The points a quarter, half, and three quarters of the way along must be
/// within this many meters of each other. This is loose, since a few dropped
/// points shift where a quarter of the length falls. Its job is to tell apart
/// two tracks which leave and arrive together, but go different ways.
const NEAR_SAMPLE_METERS: f64 = 100.0;

/// The lengths must agree to within this fraction, or `NEAR_LENGTH_METERS` if
/// that's more.
const NEAR_LENGTH_FRACTION: f64 = 0.005;
const NEAR_LENGTH_METERS: f64 = 25.0;

/// A summary of one recording, small enough to store with the activity, for
/// recognizing the same recording after another program has re-exported it.
///
/// A re-export usually can't be matched by [`content_hash`]: coordinates are
/// converted with slightly different arithmetic, and a few points go
/// missing. What survives is when and where the recording starts and stops,
/// how long the track is, and roughly where it goes.
///
/// The thresholds come from one library of about 2,500 rides held both as
/// the original FIT file and as a track in another program's GPX export. For
/// 99.5% of those pairs the first and last point times were within 2 s, the
/// first points within 2 m, the last within 6 m, the lengths within 0.5% or
/// 25 m, and the quarter points within 63 m. No two of the 2,600 FIT files,
/// and no two of the 3,947 GPX tracks, started within 10 s of each other.
///
/// Only activities whose points have timestamps get a signature.
#[derive(Debug, Clone, PartialEq)]
pub struct Signature {
    /// When the first and last points were recorded, Unix seconds.
    first_time: i64,
    last_time: i64,
    /// Meters, not counting jumps over `MAX_POINT_DISTANCE`.
    length: f64,
    /// The points at the start, each quarter of `length`, and the end.
    samples: [Coord; SAMPLES],
}

impl Signature {
    /// `point_times` is when the first and last points were recorded. `None`
    /// without it, or without any points.
    pub fn of(tracks: &MultiLineString, point_times: Option<(i64, i64)>) -> Option<Self> {
        let (first_time, last_time) = point_times?;

        // How far each point is from the one before. Lines are measured one
        // after another: the gap between two lines counts for nothing, as
        // does any jump too long to be drawn.
        let mut steps = Vec::with_capacity(tracks.iter().map(|line| line.0.len()).sum());
        for line in tracks.iter() {
            for (i, coord) in line.0.iter().enumerate() {
                let step = match i {
                    0 => 0.0,
                    _ => Haversine.distance(Point::from(line.0[i - 1]), Point::from(*coord)),
                };
                // NaN fails this test too.
                let step = if step <= MAX_POINT_DISTANCE {
                    step
                } else {
                    0.0
                };
                steps.push((*coord, step));
            }
        }

        let (first, _) = *steps.first()?;
        let length: f64 = steps.iter().map(|(_, step)| step).sum();

        let mut samples = [first; SAMPLES];
        let mut next = 1;
        let mut travelled = 0.0;
        for (coord, step) in steps {
            travelled += step;
            while next < SAMPLES - 1 && travelled >= length * next as f64 / (SAMPLES - 1) as f64 {
                samples[next] = coord;
                next += 1;
            }
            samples[SAMPLES - 1] = coord;
        }

        Some(Signature {
            first_time,
            last_time,
            length,
            samples,
        })
    }

    /// Whether the two are, as near as can be told, the same recording:
    /// started and stopped at the same second and place, the same length,
    /// and in the same places along the way. Every test must pass.
    ///
    /// This is deliberately narrow. A wrong match would drop a real activity
    /// without a word, which is worse than keeping a duplicate. The same
    /// route on another day fails on time. A copy with its start or end
    /// trimmed fails on time and length. Two rides which set off together
    /// fail as soon as one stops later, goes further, or goes another way.
    ///
    /// What it can't tell apart is two devices on one ride, started and
    /// stopped together.
    pub fn is_near(&self, other: &Signature) -> bool {
        let meters = |i: usize| {
            Haversine.distance(Point::from(self.samples[i]), Point::from(other.samples[i]))
        };
        let last = SAMPLES - 1;

        let longer = self.length.max(other.length);
        let length_tolerance = (longer * NEAR_LENGTH_FRACTION).max(NEAR_LENGTH_METERS);

        // Written so that a NaN anywhere is not a match.
        self.first_time.abs_diff(other.first_time) <= NEAR_TIME_SECS as u64
            && self.last_time.abs_diff(other.last_time) <= NEAR_TIME_SECS as u64
            && (self.length - other.length).abs() <= length_tolerance
            && meters(0) <= NEAR_START_METERS
            && meters(last) <= NEAR_END_METERS
            && (1..last).all(|i| meters(i) <= NEAR_SAMPLE_METERS)
    }

    /// The stored form: the version, then every field big-endian, with the
    /// time of the first point in front.
    ///
    /// SQLite orders blobs byte by byte. With the sign bit of the time
    /// flipped, that's the order of the times, so the signatures which
    /// started within a few seconds of this one are a short range of an
    /// index (see [`Signature::search_range`]).
    pub fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(SIGNATURE_LEN);
        bytes.push(SIGNATURE_VERSION);
        bytes.extend_from_slice(&time_key(self.first_time));
        bytes.extend_from_slice(&self.last_time.to_be_bytes());
        bytes.extend_from_slice(&self.length.to_be_bytes());
        for sample in &self.samples {
            bytes.extend_from_slice(&sample.x.to_be_bytes());
            bytes.extend_from_slice(&sample.y.to_be_bytes());
        }
        bytes
    }

    /// `None` for anything [`Signature::encode`] of this version didn't
    /// write.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != SIGNATURE_LEN || bytes[0] != SIGNATURE_VERSION {
            return None;
        }

        let (fields, _) = bytes[1..].as_chunks::<8>();
        let mut fields = fields.iter().copied();
        let mut next = || fields.next().expect("length was checked");

        let first_time = (u64::from_be_bytes(next()) ^ (1 << 63)) as i64;
        let last_time = i64::from_be_bytes(next());
        let length = f64::from_be_bytes(next());
        let mut samples = [Coord { x: 0.0, y: 0.0 }; SAMPLES];
        for sample in samples.iter_mut() {
            sample.x = f64::from_be_bytes(next());
            sample.y = f64::from_be_bytes(next());
        }

        Some(Signature {
            first_time,
            last_time,
            length,
            samples,
        })
    }

    /// Bounds, the first inclusive and the second exclusive, on the stored
    /// form of every signature which starts close enough in time to be near
    /// this one.
    pub fn search_range(&self) -> (Vec<u8>, Vec<u8>) {
        let bound = |time: i64| {
            let mut bytes = vec![SIGNATURE_VERSION];
            bytes.extend_from_slice(&time_key(time));
            bytes
        };
        (
            bound(self.first_time.saturating_sub(NEAR_TIME_SECS)),
            bound(self.first_time.saturating_add(NEAR_TIME_SECS + 1)),
        )
    }
}

/// Big-endian, and offset so that negative times sort before positive ones.
fn time_key(time: i64) -> [u8; 8] {
    ((time as u64) ^ (1 << 63)).to_be_bytes()
}

#[cfg(test)]
mod tests {
    use geo_types::LineString;

    use super::*;
    use crate::activity::{Compression, MediaType, read_all};

    fn tracks(lines: &[&[(f64, f64)]]) -> MultiLineString {
        MultiLineString::new(
            lines
                .iter()
                .map(|line| LineString::from(line.to_vec()))
                .collect(),
        )
    }

    fn hash(lines: &[&[(f64, f64)]]) -> Option<String> {
        content_hash(&tracks(lines))
    }

    const TRACK: [(f64, f64); 4] = [
        (13.400001, 52.520001),
        (13.400102, 52.520203),
        (13.400305, 52.520407),
        (13.400509, 52.520611),
    ];

    #[test]
    fn test_hash_has_a_fixed_value() {
        // Same on every run and platform: integers in a fixed byte order.
        // If this changes, so must `HASH_VERSION`.
        assert_eq!(
            hash(&[&TRACK]).unwrap(),
            "v1:14b61ab55959bfbddb4a2b39dbc63ae5"
        );
        assert_eq!(hash(&[&TRACK]), hash(&[&TRACK]));
    }

    #[test]
    fn test_hash_format() {
        let hash = hash(&[&TRACK]).unwrap();
        let (version, digest) = hash.split_once(':').unwrap();
        assert_eq!(version, "v1");
        assert_eq!(digest.len(), 32);
        assert!(digest.bytes().all(|b| b.is_ascii_hexdigit()));
    }

    #[test]
    fn test_hash_ignores_differences_below_rounding() {
        let mut noisy = TRACK;
        for (x, y) in noisy.iter_mut() {
            *x += 2e-8;
            *y -= 2e-8;
        }
        assert_eq!(hash(&[&TRACK]), hash(&[&noisy]));

        // A round trip through other units and back, as a FIT file's
        // semicircles go through.
        let scale = (1u64 << 32) as f64 / 360.0;
        let mut converted = TRACK;
        for (x, y) in converted.iter_mut() {
            *x = (*x * scale) / scale;
            *y = (*y * scale) / scale;
        }
        assert_eq!(hash(&[&TRACK]), hash(&[&converted]));
    }

    #[test]
    fn test_hash_changes_with_any_real_difference() {
        let base = hash(&[&TRACK]);

        // One point moved by a little over one rounding step.
        for i in 0..TRACK.len() {
            let mut moved = TRACK;
            moved[i].0 += 1.1e-6;
            assert_ne!(base, hash(&[&moved]), "lng of point {i}");

            let mut moved = TRACK;
            moved[i].1 -= 1.1e-6;
            assert_ne!(base, hash(&[&moved]), "lat of point {i}");
        }

        // A point removed, from either end or the middle.
        assert_ne!(base, hash(&[&TRACK[1..]]));
        assert_ne!(base, hash(&[&TRACK[..3]]));
        assert_ne!(base, hash(&[&[TRACK[0], TRACK[1], TRACK[3]]]));

        // A point repeated.
        assert_ne!(base, hash(&[&[TRACK[0], TRACK[0], TRACK[1], TRACK[2]]]));

        // Reversed.
        let mut reversed = TRACK;
        reversed.reverse();
        assert_ne!(base, hash(&[&reversed]));

        // Longitude and latitude swapped.
        let swapped: Vec<_> = TRACK.iter().map(|(x, y)| (*y, *x)).collect();
        assert_ne!(base, hash(&[&swapped]));
    }

    #[test]
    fn test_hash_depends_on_how_lines_are_split() {
        let whole = hash(&[&TRACK]);
        let halves = hash(&[&TRACK[..2], &TRACK[2..]]);
        let uneven = hash(&[&TRACK[..1], &TRACK[1..]]);
        let other = hash(&[&TRACK[..3], &TRACK[3..]]);

        assert_ne!(whole, halves);
        assert_ne!(halves, uneven);
        assert_ne!(uneven, other);
        assert_ne!(hash(&[&TRACK[2..], &TRACK[..2]]), halves, "order of lines");

        // Lines with no points draw nothing and change nothing.
        assert_eq!(whole, hash(&[&[], &TRACK, &[]]));
        assert_eq!(halves, hash(&[&TRACK[..2], &[], &TRACK[2..]]));
    }

    #[test]
    fn test_hash_rounding_boundary() {
        // Rounding is to the nearest millionth, so values just either side
        // of a half step land in different cells, however close they are.
        // This is the limit of what rounding can do, and why a re-export at
        // another precision rarely matches.
        let below = [(13.0, 52.0), (13.000_000_499, 52.1)];
        let above = [(13.0, 52.0), (13.000_000_501, 52.1)];
        assert_ne!(hash(&[&below]), hash(&[&above]));

        // Within one cell, the same distance apart changes nothing.
        let low = [(13.0, 52.0), (13.000_000_001, 52.1)];
        let high = [(13.0, 52.0), (13.000_000_003, 52.1)];
        assert_eq!(hash(&[&low]), hash(&[&high]));

        // Either side of zero is the same cell.
        let negative = [(13.0, 52.0), (-0.000_000_1, 52.1)];
        let positive = [(13.0, 52.0), (0.000_000_1, 52.1)];
        assert_eq!(hash(&[&negative]), hash(&[&positive]));
    }

    #[test]
    fn test_no_hash_without_two_distinct_points() {
        assert_eq!(hash(&[]), None);
        assert_eq!(hash(&[&[]]), None);
        assert_eq!(hash(&[&[(13.4, 52.5)]]), None);

        // A GPS which never moved, in one line or several.
        assert_eq!(hash(&[&[(13.4, 52.5); 500]]), None);
        assert_eq!(hash(&[&[(13.4, 52.5)], &[(13.4, 52.5)]]), None);
        assert_eq!(hash(&[&[(13.4, 52.5), (13.400_000_000_1, 52.5)]]), None);

        // One point in each of two lines draws nothing either, but they're
        // distinct, so there's something to compare.
        assert!(hash(&[&[(13.4, 52.5)], &[(13.5, 52.5)]]).is_some());
        assert!(hash(&[&[(13.4, 52.5), (13.4, 52.500_001)]]).is_some());
    }

    #[test]
    fn test_hash_survives_nonsense_coordinates() {
        let nonsense = [
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::MAX,
            f64::MIN,
            f64::MIN_POSITIVE,
            1e300,
            -1e300,
            181.0,
            -9999.0,
            -0.0,
        ];

        for a in nonsense {
            for b in nonsense {
                let line = [(13.4, 52.5), (a, b), (13.5, 52.6)];
                let hash = hash(&[&line]).expect("two distinct points");
                assert_eq!(hash.len(), 35, "({a}, {b})");
            }
        }

        // Still the same from one call to the next.
        let line = [(f64::NAN, 1e300), (13.5, f64::NEG_INFINITY)];
        assert_eq!(hash(&[&line]), hash(&[&line]));
    }

    #[test]
    fn test_hash_of_a_very_long_track() {
        // Ten days at one point a second.
        let line: Vec<_> = (0..864_000)
            .map(|i| (13.0 + i as f64 * 1e-5, 52.0 + (i % 1000) as f64 * 1e-5))
            .collect();

        let start = std::time::Instant::now();
        let first = hash(&[&line]).unwrap();
        let elapsed = start.elapsed();
        assert!(elapsed.as_secs() < 5, "took {elapsed:?}");

        let mut changed = line.clone();
        changed[863_999].0 += 2e-6;
        assert_ne!(first, hash(&[&changed]).unwrap(), "the last point counts");
    }

    fn gpx_hash(xml: &str) -> Option<String> {
        let reader = std::io::Cursor::new(xml.as_bytes().to_vec());
        let activity = read_all(reader, MediaType::Gpx, Compression::None, false)
            .next()
            .unwrap()
            .unwrap()
            .unwrap();
        content_hash(&activity.tracks)
    }

    #[test]
    fn test_hash_ignores_gpx_formatting() {
        let plain = r#"<gpx><trk><name>One</name><trkseg>
            <trkpt lat="52.52" lon="13.4"><ele>30</ele><time>2024-01-01T10:00:00Z</time></trkpt>
            <trkpt lat="52.5201" lon="13.4001"><ele>31</ele><time>2024-01-01T10:00:05Z</time></trkpt>
            <trkpt lat="52.5202" lon="13.4002"><ele>32</ele><time>2024-01-01T10:00:10Z</time></trkpt>
        </trkseg></trk></gpx>"#;

        // Padded numbers, attributes the other way around, a leading plus,
        // and different whitespace.
        let padded = r#"<gpx><trk><name>One</name><trkseg><trkpt lon="13.40000000" lat="52.52000000"><ele>30</ele><time>2024-01-01T10:00:00Z</time></trkpt><trkpt lon="13.400100" lat="52.520100"><ele>31</ele><time>2024-01-01T10:00:05Z</time></trkpt>
            <trkpt
                lon='013.4002'
                lat='52.52020000000'><ele>32</ele><time>2024-01-01T10:00:10Z</time></trkpt>
        </trkseg></trk></gpx>"#;

        // Everything but the coordinates: name, type, times, elevation.
        let renamed = r#"<gpx><trk><name>Another</name><type>hiking</type><trkseg>
            <trkpt lat="52.52" lon="13.4"><ele>999</ele><time>2025-06-01T08:00:00Z</time></trkpt>
            <trkpt lat="52.5201" lon="13.4001"></trkpt>
            <trkpt lat="52.5202" lon="13.4002"><time>2025-06-01T09:00:00Z</time></trkpt>
        </trkseg></trk></gpx>"#;

        let hash = gpx_hash(plain);
        assert!(hash.is_some());
        assert_eq!(hash, gpx_hash(padded));
        assert_eq!(hash, gpx_hash(renamed));

        // A real difference, in the same formatting.
        assert_ne!(hash, gpx_hash(&plain.replace("13.4002", "13.4003")));

        // The same points in two segments.
        let split = plain.replace(
            r#"<trkpt lat="52.5202""#,
            r#"</trkseg><trkseg><trkpt lat="52.5202""#,
        );
        assert_ne!(hash, gpx_hash(&split));
    }

    // Signatures

    const T0: i64 = 1_700_000_000;

    /// A loop of about 4 km: one point a second for ten minutes, around a
    /// circle.
    fn ride() -> Vec<(f64, f64)> {
        (0..600)
            .map(|i| {
                let angle = f64::from(i) / 600.0 * std::f64::consts::TAU;
                (13.4 + 0.009 * angle.cos(), 52.5 + 0.0055 * angle.sin())
            })
            .collect()
    }

    fn signature(line: &[(f64, f64)], first_time: i64) -> Signature {
        let last_time = first_time + line.len() as i64 - 1;
        Signature::of(&tracks(&[line]), Some((first_time, last_time))).unwrap()
    }

    /// What another program makes of a recording: every coordinate a hair
    /// off, and a point missing here and there.
    fn exported(line: &[(f64, f64)]) -> Vec<(f64, f64)> {
        line.iter()
            .enumerate()
            .filter(|(i, _)| *i == 0 || i % 37 != 0)
            .map(|(_, (x, y))| (x * (1.0 + 4.7e-10), y * (1.0 + 4.7e-10)))
            .collect()
    }

    #[test]
    fn test_signature_matches_a_reexport() {
        let original = ride();
        let export = exported(&original);
        assert!(export.len() < original.len());
        assert_ne!(hash(&[&original]), hash(&[&export]), "not a copy");

        let a = signature(&original, T0);
        // The export lost points, not time.
        let b = Signature::of(&tracks(&[&export]), Some((T0, T0 + 599))).unwrap();
        assert!(a.is_near(&b));
        assert!(b.is_near(&a));
        assert!(a.is_near(&a));

        // Its last point dropped too, and its clock a second off.
        let short = &export[..export.len() - 1];
        let c = Signature::of(&tracks(&[short]), Some((T0 + 1, T0 + 598))).unwrap();
        assert!(a.is_near(&c));
        assert!(c.is_near(&a));
    }

    #[test]
    fn test_signature_rejects_other_times() {
        let line = ride();
        let a = signature(&line, T0);

        // The same route on another day, an hour later, or a moment later.
        for shift in [86_400, -86_400, 3600, 60, 3, -3] {
            assert!(!a.is_near(&signature(&line, T0 + shift)), "{shift}");
        }
        for shift in [0, 1, -1, 2, -2] {
            assert!(a.is_near(&signature(&line, T0 + shift)), "{shift}");
        }

        // Started together, stopped apart.
        let tracks = tracks(&[&line]);
        let stopped_later = Signature::of(&tracks, Some((T0, T0 + 599 + 3))).unwrap();
        assert!(!a.is_near(&stopped_later));
    }

    #[test]
    fn test_signature_rejects_a_trimmed_copy() {
        let line = ride();
        let a = signature(&line, T0);

        // A minute off the start: it begins later, and elsewhere.
        assert!(!a.is_near(&signature(&line[60..], T0 + 60)));
        // A minute off the end.
        assert!(!a.is_near(&signature(&line[..540], T0)));
        // Ten seconds off each.
        assert!(!a.is_near(&signature(&line[10..590], T0 + 10)));
        // The second half only, or the first.
        assert!(!a.is_near(&signature(&line[300..], T0 + 300)));
        assert!(!a.is_near(&signature(&line[..300], T0)));

        // Even with the times as they were, as if only points were cut:
        // the length gives it away.
        let cut = tracks(&[&line[..540]]);
        assert!(!a.is_near(&Signature::of(&cut, Some((T0, T0 + 599))).unwrap()));
    }

    #[test]
    fn test_signature_rejects_another_ride_from_the_same_start() {
        let line = ride();
        let a = signature(&line, T0);

        // Two riders set off together, and are back at the same moment,
        // having gone around opposite ways. Same times, same start and end,
        // same length: only the places in between differ.
        let mut reversed = line.clone();
        reversed.reverse();
        reversed.rotate_right(1);
        assert_eq!(reversed[0], line[0]);
        let b = signature(&reversed, T0);
        assert!((a.length - b.length).abs() < 1.0);
        assert!(!a.is_near(&b));

        // One rider goes a little further out on the same loop.
        let wider: Vec<_> = line
            .iter()
            .map(|(x, y)| (13.4 + (x - 13.4) * 1.03, 52.5 + (y - 52.5) * 1.03))
            .collect();
        assert!(!a.is_near(&signature(&wider, T0)));

        // They share the first half, then one turns off.
        let mut turned = line.clone();
        for (i, point) in turned.iter_mut().enumerate().skip(300) {
            point.1 += (i - 300) as f64 * 0.00002;
        }
        assert!(!a.is_near(&signature(&turned, T0)));

        // The same shape somewhere else: 20 m to the east.
        let moved: Vec<_> = line.iter().map(|(x, y)| (x + 0.0003, *y)).collect();
        assert!(!a.is_near(&signature(&moved, T0)));
    }

    #[test]
    fn test_signature_cannot_tell_two_devices_on_one_ride_apart() {
        // The known limit of the rule. Two devices on the same handlebars,
        // started and stopped together, differ by less than a re-export can.
        let line = ride();
        let other: Vec<_> = line.iter().map(|(x, y)| (x + 0.00002, *y)).collect();
        assert!(signature(&line, T0).is_near(&signature(&other, T0 + 1)));
    }

    #[test]
    fn test_signature_needs_times_and_points() {
        let line = ride();
        assert_eq!(Signature::of(&tracks(&[&line]), None), None);
        assert_eq!(Signature::of(&tracks(&[]), Some((T0, T0))), None);
        assert_eq!(Signature::of(&tracks(&[&[]]), Some((T0, T0))), None);

        // One point is enough to have one. It has no length.
        let single = Signature::of(&tracks(&[&[(13.4, 52.5)]]), Some((T0, T0))).unwrap();
        assert_eq!(single.length, 0.0);
        assert!(single.is_near(&single));
    }

    #[test]
    fn test_signature_length_and_samples() {
        // Due north along a meridian, 0.001 degrees (111.2 m) a step.
        let line: Vec<_> = (0..=100)
            .map(|i| (13.0, 52.0 + f64::from(i) * 0.001))
            .collect();
        let sig = signature(&line, T0);
        assert!((sig.length - 11_119.5).abs() < 1.0, "{}", sig.length);

        // Each sample is the first point at or past its share of the length.
        let expected = [52.0, 52.025, 52.05, 52.075, 52.1];
        for (sample, expected) in sig.samples.iter().zip(expected) {
            assert_eq!(sample.x, 13.0);
            assert!((sample.y - expected).abs() < 0.0011, "{}", sample.y);
        }
        assert_eq!(sig.samples[0].y, 52.0);
        assert_eq!(sig.samples[4], Coord::from(line[100]));

        // The same in two lines: the gap between them isn't travelled, and
        // nor is a jump too long to draw.
        let split =
            Signature::of(&tracks(&[&line[..50], &line[50..]]), Some((T0, T0 + 100))).unwrap();
        assert!((sig.length - split.length - 111.2).abs() < 0.1);

        let mut far = line.clone();
        far.push((13.0, 60.0));
        let jumped = signature(&far, T0);
        assert!((jumped.length - sig.length).abs() < 1e-6);
        assert_eq!(jumped.samples[4], Coord { x: 13.0, y: 60.0 });
    }

    #[test]
    fn test_signature_round_trip() {
        let sig = signature(&ride(), T0);
        let bytes = sig.encode();
        assert_eq!(bytes.len(), SIGNATURE_LEN);
        assert_eq!(bytes[0], SIGNATURE_VERSION);
        assert_eq!(Signature::decode(&bytes), Some(sig.clone()));

        // Anything else isn't one.
        assert_eq!(Signature::decode(&[]), None);
        assert_eq!(Signature::decode(&bytes[1..]), None);
        assert_eq!(Signature::decode(&[bytes.clone(), vec![0]].concat()), None);
        let mut other_version = bytes.clone();
        other_version[0] = 2;
        assert_eq!(Signature::decode(&other_version), None);

        // Times before 1970 and at the limits survive too.
        for time in [i64::MIN, -1, 0, 1, i64::MAX] {
            let mut odd = sig.clone();
            odd.first_time = time;
            odd.last_time = time;
            assert_eq!(Signature::decode(&odd.encode()), Some(odd.clone()));
            let (from, to) = odd.search_range();
            assert!(from <= to, "{time}");
        }
    }

    #[test]
    fn test_signature_search_range_follows_time() {
        // Stored signatures sort by the time of their first point, which is
        // what lets an index find the ones close in time.
        let line = ride();
        let times = [
            -5_000_000_000,
            -3,
            -1,
            0,
            1,
            2,
            3,
            T0 - 3,
            T0,
            T0 + 2,
            T0 + 3,
        ];
        let encoded: Vec<_> = times
            .iter()
            .map(|t| signature(&line, *t).encode())
            .collect();
        assert!(encoded.windows(2).all(|w| w[0] < w[1]));

        for (i, time) in times.iter().enumerate() {
            let (from, to) = signature(&line, *time).search_range();
            for (j, other) in times.iter().enumerate() {
                let in_range = from <= encoded[j] && encoded[j] < to;
                assert_eq!(in_range, (time - other).abs() <= 2, "{i} {j}");
            }
        }
    }

    #[test]
    fn test_signature_survives_nonsense() {
        let nonsense = [f64::NAN, f64::INFINITY, -1e300, 500.0];
        let good = signature(&ride(), T0);

        for a in nonsense {
            for b in nonsense {
                let mut line = ride();
                line[0] = (a, b);
                line[300] = (b, a);
                let bad = signature(&line, T0);
                assert!(!good.is_near(&bad));
                assert!(!bad.is_near(&good));
                assert_eq!(
                    Signature::decode(&bad.encode()).map(|s| s.encode()),
                    Some(bad.encode())
                );
            }
        }

        // Times at the limits don't overflow.
        let tracks = tracks(&[&ride()]);
        let early = Signature::of(&tracks, Some((i64::MIN, i64::MIN))).unwrap();
        let late = Signature::of(&tracks, Some((i64::MAX, i64::MAX))).unwrap();
        assert!(!early.is_near(&late));
        assert!(early.is_near(&early));
        early.search_range();
        late.search_range();
    }
}
