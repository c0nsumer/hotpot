//! Spotting the same activity imported twice.
//!
//! An activity is identified by its `activities.file` key, so the same ride
//! under another path, file name, or source would otherwise be stored and
//! drawn twice. [`content_hash`] gives every activity a second identity, made
//! from the points themselves.

use geo_types::MultiLineString;
use sha2::{Digest, Sha256};

/// How an activity was found to be a duplicate of another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchKind {
    /// The same [`content_hash`].
    Content,
}

impl MatchKind {
    /// As stored in `duplicate_activities.kind`.
    pub fn as_str(&self) -> &'static str {
        match self {
            MatchKind::Content => "content",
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
}
