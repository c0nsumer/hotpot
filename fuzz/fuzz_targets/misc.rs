#![no_main]
//! The small parsers: gradients, bounds, tile paths, coordinates, dates, XML
//! times, file names, and the `--join` CSV file.

use std::cell::RefCell;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

use hotpot::activity::{self, ImportOptions, PropertySource};
use hotpot::db::{ActivityFilter, Config, Database};
use hotpot::raster::{self, LinearGradient};
use hotpot::tile::{LngLat, Tile, WebMercatorViewport};
use hotpot_fuzz::timed;
use libfuzzer_sys::fuzz_target;

const GPX: &str = r#"<gpx><trk><name>t</name><trkseg>
<trkpt lat="52.5" lon="13.4"></trkpt><trkpt lat="52.51" lon="13.41"></trkpt>
<trkpt lat="52.52" lon="13.42"></trkpt></trkseg></trk></gpx>"#;

/// A directory with one activity in it, for the CSV to be joined to.
fn import_dir() -> PathBuf {
    let base = std::env::var("HOTPOT_FUZZ_TMP_DIR").unwrap_or_else(|_| "tmp".to_owned());
    let dir = PathBuf::from(base).join(format!("misc-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("activities")).unwrap();
    std::fs::write(dir.join("activities/a.gpx"), GPX).unwrap();
    dir.canonicalize().unwrap()
}

thread_local! {
    static DB: RefCell<Database> = RefCell::new(Database::memory().unwrap());
    static DIR: PathBuf = import_dir();
}

fuzz_target!(|data: &[u8]| {
    let Some((pick, rest)) = data.split_first() else {
        return;
    };

    timed("misc", data, Duration::from_millis(250), || {
        if pick % 8 == 7 {
            // The CSV is read as bytes.
            DIR.with(|dir| {
                let csv = dir.join("meta.csv");
                std::fs::write(&csv, rest).unwrap();
                let Ok(source) = PropertySource::from_csv(&csv) else {
                    return;
                };
                DB.with_borrow(|db| {
                    db.reset_activities().unwrap();
                    let summary = activity::import_path(
                        &dir.join("activities"),
                        db,
                        &Config::default(),
                        &source,
                        &ImportOptions::default(),
                    )
                    .unwrap_or_else(|err| panic!("import failed: {err:?}"));
                    assert_eq!(summary.failed, 0, "{summary:?}");
                    assert_eq!(summary.imported, 1, "{summary:?}");
                });
            });
            return;
        }

        let Ok(text) = std::str::from_utf8(rest) else {
            return;
        };
        match pick % 8 {
            0 => {
                if let Ok(gradient) = LinearGradient::from_str(text) {
                    let png = raster::encode_empty_png(4, 4, &gradient);
                    assert!(!png.is_empty());
                }
            }
            1 => {
                if let Ok(viewport) = WebMercatorViewport::from_str(text) {
                    assert!(viewport.width() > 0.0 && viewport.height() > 0.0);
                    DB.with_borrow(|db| {
                        for (w, h) in [(1, 1), (64, 48), (3000, 1), (1, 3000)] {
                            let png = raster::render_view(
                                viewport.clone(),
                                &raster::ORANGE.gradient,
                                w,
                                h,
                                &ActivityFilter::new(None, None, None),
                                db,
                                &Config::default(),
                            );
                            assert!(png.is_ok(), "{:?}", png.err());
                        }
                    });
                }
            }
            2 => {
                if let Ok(tile) = Tile::from_str(text) {
                    assert!(tile.is_valid());
                    let bbox = tile.xy_bounds();
                    assert!(bbox.contains(
                        (bbox.left + bbox.right) / 2.0,
                        (bbox.top + bbox.bot) / 2.0
                    ));
                }
            }
            3 => {
                if let Ok(pt) = LngLat::from_latlng_str(text) {
                    let _ = pt.xy().map(|xy| (xy.tile(16), xy.meter_scale()));
                }
            }
            4 => {
                let _ = hotpot::date::try_parse(text);
            }
            5 => {
                if let Some(t) = hotpot::file::xml::parse_time(rest) {
                    let _ = t.unix_timestamp();
                }
                let _ = hotpot::file::xml::unescape_free_text(rest);
                let _ = hotpot::file::xml::resolve_entity(text);
            }
            _ => {
                let _ = activity::get_file_type(text);
                let _ = activity::track_key(text, rest.len());
            }
        }
    });
});
