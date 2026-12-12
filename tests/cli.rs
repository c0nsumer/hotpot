use assert_cmd::assert::Assert;
use assert_cmd::cargo_bin;
use assert_cmd::prelude::*;
use std::fs;
use std::path::Path;
use std::process::Command;
use tempfile::tempdir;

fn build_subcommand(db_path: &Path, subcommand: &str, args: &[&str]) -> Assert {
    Command::new(cargo_bin!())
        .arg("--db")
        .arg(db_path)
        .arg(subcommand)
        .args(args)
        .assert()
}

fn get_activity_count(db_path: &Path) -> usize {
    let assert = build_subcommand(db_path, "activities", &["--count"]);
    let result = assert.success();
    let output = result.get_output();
    let count = String::from_utf8_lossy(&output.stdout);
    count.trim().parse().expect("valid count")
}

const TEST_DATA_DIR: &str = "tests/fixtures/";

#[test]
fn test_import_and_activities_count() {
    let temp_dir = tempdir().unwrap();
    let db_path = temp_dir.path().join("test.sqlite3");

    build_subcommand(
        &db_path,
        "import",
        &[
            TEST_DATA_DIR,
            "--join",
            &format!("{}/metadata.csv", TEST_DATA_DIR),
        ],
    )
    .success();

    assert_eq!(get_activity_count(&db_path), 3);

    let filtered_assert = build_subcommand(
        &db_path,
        "activities",
        &[
            "--filter",
            // The CSV has `ride` and `run`, stored as `cycling` and `running`.
            "activity_type in [cycling, running]",
            "--before=2025-09-01",
        ],
    );
    let filtered_result = filtered_assert.success();
    let filtered_output = filtered_result.get_output();

    let filtered_output_str = String::from_utf8_lossy(&filtered_output.stdout);
    let lines: Vec<&str> = filtered_output_str.lines().collect();
    assert_eq!(lines.len(), 1, "Should match only one activity");
    assert!(lines[0].contains("sample.gpx"));
}

#[test]
fn test_import_fit_file() {
    let temp_dir = tempdir().unwrap();
    let db_path = temp_dir.path().join("test.sqlite3");

    build_subcommand(
        &db_path,
        "import",
        &[&format!("{}activities/sample.fit", TEST_DATA_DIR)],
    )
    .success();

    assert_eq!(get_activity_count(&db_path), 1);

    let filtered_assert = build_subcommand(&db_path, "activities", &[]);
    let filtered_result = filtered_assert.success();
    let filtered_output = filtered_result.get_output();

    let filtered_output_str = String::from_utf8_lossy(&filtered_output.stdout);
    let lines: Vec<&str> = filtered_output_str.lines().collect();

    // Not a great test, but check that we've pulled something out of both the
    // FileId/Session blocks
    assert!(lines[0].contains(r#""manufacturer":"garmin","#));
    assert!(lines[0].contains(r#""total_calories":1188,"#));
}

#[test]
fn test_strava_export_keys_by_activity_id() {
    let temp_dir = tempdir().unwrap();
    let db_path = temp_dir.path().join("test.sqlite3");

    // A metadata CSV with an `Activity ID` column marks a Strava export, so
    // activities are stored keyed by `strava:{id}` rather than their file path.
    build_subcommand(
        &db_path,
        "import",
        &[
            TEST_DATA_DIR,
            "--join",
            &format!("{}/strava_export.csv", TEST_DATA_DIR),
        ],
    )
    .success();

    let assert = build_subcommand(&db_path, "activities", &[]);
    let result = assert.success();
    let output = String::from_utf8_lossy(&result.get_output().stdout);

    assert!(
        output.contains("strava:19387121985"),
        "expected strava-keyed file, got: {output}"
    );
    assert!(
        !output.contains("sample.gpx"),
        "file path should not be used as the key: {output}"
    );
}

#[test]
fn test_import_deduplication() {
    let temp_dir = tempdir().unwrap();
    let db_path = temp_dir.path().join("test.sqlite3");

    // Import the activities twice
    build_subcommand(&db_path, "import", &[TEST_DATA_DIR]).success();
    build_subcommand(&db_path, "import", &[TEST_DATA_DIR]).success();

    assert_eq!(
        get_activity_count(&db_path),
        3,
        "Should deduplicate identical imports"
    );
}

#[test]
fn test_import_multi_track_gpx() {
    let temp_dir = tempdir().unwrap();
    let db_path = temp_dir.path().join("test.sqlite3");

    // Five tracks: three are importable, one is unreadable, and one is virtual.
    let file = "tests/fixtures_multitrack/multi_track.gpx";
    build_subcommand(&db_path, "import", &[file]).success();
    assert_eq!(get_activity_count(&db_path), 3);

    let assert = build_subcommand(&db_path, "activities", &[]);
    let result = assert.success();
    let output = String::from_utf8_lossy(&result.get_output().stdout);
    let lines: Vec<_> = output.lines().collect();

    // The first track is keyed by the file alone, later ones by position.
    assert!(lines.iter().any(|l| l.contains("multi_track.gpx\"")));
    assert!(lines.iter().any(|l| l.contains("multi_track.gpx#2\"")));
    assert!(lines.iter().any(|l| l.contains("multi_track.gpx#5\"")));
    assert!(output.contains("Spring R&R <fast> ---- Racing"), "{output}");

    // Importing again doesn't duplicate anything.
    build_subcommand(&db_path, "import", &[file]).success();
    build_subcommand(&db_path, "import", &["tests/fixtures_multitrack/"]).success();
    assert_eq!(get_activity_count(&db_path), 3);
}

#[test]
fn test_tile_rendering_with_empty_db() {
    let temp_dir = tempdir().unwrap();
    let db_path = temp_dir.path().join("test.sqlite3");
    let output_file = temp_dir.path().join("tile.png");

    // Ensure the DB exists, but doesn't actually contain any activities.
    build_subcommand(
        &db_path,
        "import",
        &[&format!("{}activities/no_track_data.tcx", TEST_DATA_DIR)],
    )
    .success();

    build_subcommand(
        &db_path,
        "tile",
        &[
            "0/0/0",
            "--width=256",
            "--output",
            output_file.to_str().unwrap(),
        ],
    )
    .success();

    assert!(
        output_file.exists(),
        "Tile should be rendered even with empty DB"
    );
}

#[test]
fn test_import_and_tile_rendering() {
    let temp_dir = tempdir().unwrap();
    let db_path = temp_dir.path().join("test.sqlite3");
    let output_file = temp_dir.path().join("tile.png");

    build_subcommand(&db_path, "import", &[TEST_DATA_DIR]).success();

    build_subcommand(
        &db_path,
        "tile",
        &[
            "0/0/0",
            "--width=256",
            "--output",
            output_file.to_str().unwrap(),
        ],
    )
    .success();

    assert!(output_file.exists(), "Tile should be rendered");
    let metadata = fs::metadata(&output_file).unwrap();
    assert!(metadata.len() > 0, "Tile should have content");
}

#[test]
fn test_filter_by_date_after() {
    let temp_dir = tempdir().unwrap();
    let db_path = temp_dir.path().join("test.sqlite3");

    build_subcommand(&db_path, "import", &[TEST_DATA_DIR]).success();

    let assert = build_subcommand(&db_path, "activities", &["--before", "2023-07-01"]);
    let result = assert.success();
    let output = result.get_output();

    let activities = String::from_utf8_lossy(&output.stdout);
    assert_eq!(activities.lines().count(), 1);
    assert!(activities.contains("sample.fit"));
}

#[test]
fn test_virtual_activities_skipped() {
    let temp_dir = tempdir().unwrap();
    let db_path = temp_dir.path().join("test.sqlite3");

    // Import the virtual ride GPX/FIT files
    build_subcommand(
        &db_path,
        "import",
        &[&format!("{}/activities/virtual/", TEST_DATA_DIR)],
    )
    .success();

    // The virtual activity should be skipped, so count should be 0
    assert_eq!(
        get_activity_count(&db_path),
        0,
        "Virtual GPX activities should be skipped"
    );
}

#[test]
fn test_add_mask() {
    let temp_dir = tempdir().unwrap();
    let db_path = temp_dir.path().join("test.sqlite3");

    let assert = build_subcommand(
        &db_path,
        "mask",
        &["add", "home", "--latlng=52.5200,13.4050", "--radius=500"],
    );
    let result = assert.success();
    let output = result.get_output();

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("home - 52.52000,13.40500 (radius: 500m)"));
}

#[test]
fn test_remove_mask() {
    let temp_dir = tempdir().unwrap();
    let db_path = temp_dir.path().join("test.sqlite3");

    build_subcommand(&db_path, "mask", &["add", "home", "--latlng=10,10"]).success();
    build_subcommand(&db_path, "mask", &["add", "work", "--latlng=0,0"]).success();

    build_subcommand(&db_path, "mask", &["remove", "home"]).success();

    let list_assert = build_subcommand(&db_path, "mask", &["list"]);
    let list_result = list_assert.success();
    let list_output = list_result.get_output();
    let list_stdout = String::from_utf8_lossy(&list_output.stdout);

    assert!(list_stdout.contains("work"));
    assert!(!list_stdout.contains("home"));
}

#[test]
fn test_mask_duplicate_name_updates() {
    let temp_dir = tempdir().unwrap();
    let db_path = temp_dir.path().join("test.sqlite3");

    build_subcommand(
        &db_path,
        "mask",
        &["add", "home", "--latlng=52.5200,13.4050"],
    )
    .success();

    // Add same name with different coordinates - should replace
    build_subcommand(
        &db_path,
        "mask",
        &["add", "home", "--latlng=51.5074,0.1278", "--radius=1000"],
    )
    .success();

    // List masks - should only have one
    let list_result = build_subcommand(&db_path, "mask", &["list"]).success();
    let list_output = String::from_utf8_lossy(&list_result.get_output().stdout);
    assert_eq!(list_output.matches("home").count(), 1);
    assert!(list_output.contains("home - 51.50740,0.12780 (radius: 1000m)"));
}

#[test]
fn test_filter_not_equal() {
    let temp_dir = tempdir().unwrap();
    let db_path = temp_dir.path().join("test.sqlite3");

    // Import without metadata join - activities won't have activity_type
    build_subcommand(&db_path, "import", &[TEST_DATA_DIR]).success();

    let assert = build_subcommand(
        &db_path,
        "activities",
        &["--filter", "manufacturer != garmin"],
    );
    let result = assert.success();
    let output = result.get_output();

    let activities = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = activities.lines().collect();

    // Should return gpx and tcx (no manufacturer property), but not fit (manufacturer=garmin)
    assert_eq!(
        lines.len(),
        2,
        "Should match activities without the property"
    );
    assert!(
        activities.contains("sample.gpx"),
        "Should contain gpx (no manufacturer)"
    );
    assert!(
        activities.contains("sample.tcx"),
        "Should contain tcx (no manufacturer)"
    );
    assert!(
        !activities.contains("sample.fit"),
        "Should not contain fit (manufacturer=garmin)"
    );
}

#[test]
fn test_export_pmtiles() {
    use pmtiles::{PmTilesReader, TileCoord, TileType};

    let temp_dir = tempdir().unwrap();
    let db_path = temp_dir.path().join("test.sqlite3");
    let output_file = temp_dir.path().join("heatmap.pmtiles");
    let tile_file = temp_dir.path().join("tile.png");

    build_subcommand(&db_path, "import", &[TEST_DATA_DIR]).success();

    let assert = build_subcommand(
        &db_path,
        "export",
        &[
            output_file.to_str().unwrap(),
            "--max-zoom=11",
            "--tile-size=256",
            "--gradient=orange",
            "--name=Test heatmap",
            "--attribution=me",
        ],
    );
    let result = assert.success();
    let stdout = String::from_utf8_lossy(&result.get_output().stdout);
    assert!(stdout.starts_with("Exported "), "got: {stdout}");

    let reader = PmTilesReader::new_with_path(&output_file).unwrap();

    let header = reader.get_header();
    assert_eq!(header.spec_version(), 3);
    assert_eq!(header.tile_type, TileType::Png);
    // The fixture activities are too short to draw anything below zoom 2 at
    // this size, and blank tiles are left out.
    assert_eq!((header.min_zoom, header.max_zoom), (2, 11));
    assert!(header.clustered());
    assert!(header.min_longitude < header.max_longitude);
    assert!(header.min_latitude < header.max_latitude);
    assert!((header.min_longitude..=header.max_longitude).contains(&header.center_longitude));
    assert!((header.min_latitude..=header.max_latitude).contains(&header.center_latitude));
    assert_eq!(header.n_addressed_tiles().map(|n| n.get()), Some(24));
    assert_ne!(header.leaf_offset(), 0);

    let metadata: serde_json::Value =
        serde_json::from_str(&reader.get_metadata().unwrap()).unwrap();
    assert_eq!(metadata["name"], "Test heatmap");
    assert_eq!(metadata["attribution"], "me");
    assert_eq!(metadata["format"], "png");
    assert_eq!(metadata.get("description"), None);

    // The archived tile should be identical to one rendered directly.
    let archived = reader
        .get_tile(TileCoord::new(10, 174, 408).unwrap())
        .unwrap()
        .expect("tile with activity data");
    assert_eq!(
        reader.get_tile(TileCoord::new(0, 0, 0).unwrap()).unwrap(),
        None
    );

    let decoder = png::Decoder::new(std::io::Cursor::new(&archived));
    let mut png_reader = decoder.read_info().unwrap();
    assert_eq!(png_reader.info().width, 256);
    assert_eq!(png_reader.info().color_type, png::ColorType::Indexed);
    let mut pixels = vec![0; png_reader.output_buffer_size().unwrap()];
    png_reader.next_frame(&mut pixels).unwrap();
    assert!(pixels.iter().any(|&px| px > 0), "tile should have data");

    build_subcommand(
        &db_path,
        "tile",
        &[
            "10/174/408",
            "--width=256",
            "--gradient=1:fc4a1a;10:f7b733;50:fdedce",
            "--output",
            tile_file.to_str().unwrap(),
        ],
    )
    .success();
    assert_eq!(archived.as_ref(), fs::read(&tile_file).unwrap().as_slice());
}

#[test]
fn test_export_pmtiles_invalid_options() {
    let temp_dir = tempdir().unwrap();
    let db_path = temp_dir.path().join("test.sqlite3");
    let output_file = temp_dir.path().join("heatmap.pmtiles");
    let output = output_file.to_str().unwrap();

    build_subcommand(&db_path, "import", &[TEST_DATA_DIR]).success();

    for args in [
        // Above the highest stored zoom
        &[output, "--max-zoom=17"][..],
        &[output, "--min-zoom=9", "--max-zoom=8"],
        &[output, "--tile-size=300"],
        &[output, "--gradient=nope"],
        // Inverted, then out of range
        &[output, "--bounds=10,10,-10,-10"],
        &[output, "--bounds=-10,-95,10,10"],
        // Matches nothing
        &[output, "--before=1990-01-01"],
        &[output, "--bounds=-1,-1,1,1", "--min-zoom=10"],
    ] {
        build_subcommand(&db_path, "export", args).failure();
        assert!(!output_file.exists(), "{args:?} left a file behind");
    }

    // An archive that is already there survives an export that fails, and
    // nothing else is left in the directory.
    fs::write(&output_file, b"an earlier export").unwrap();
    for args in [
        &[output, "--tile-size=300"][..],
        &[output, "--before=1990-01-01"],
    ] {
        build_subcommand(&db_path, "export", args).failure();
        assert_eq!(fs::read(&output_file).unwrap(), b"an earlier export");
    }
    let partial = fs::read_dir(temp_dir.path())
        .unwrap()
        .filter_map(|entry| entry.ok())
        .any(|entry| entry.file_name().to_string_lossy().ends_with(".partial"));
    assert!(!partial, "a partial archive was left behind");

    // And a good export replaces it.
    build_subcommand(&db_path, "export", &[output]).success();
    assert_ne!(fs::read(&output_file).unwrap(), b"an earlier export");

    // A directory can't be replaced by the archive. That is refused before
    // anything is rendered, not when the finished archive is moved there.
    let dir = temp_dir.path().join("a-directory");
    fs::create_dir(&dir).unwrap();
    let result = build_subcommand(&db_path, "export", &[dir.to_str().unwrap()]).failure();
    let stderr = String::from_utf8_lossy(&result.get_output().stderr);
    assert!(stderr.contains("output path is a directory"), "{stderr}");
    assert!(!stderr.contains("starting PMTiles export"), "{stderr}");
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
}

#[cfg(unix)]
#[test]
fn test_export_pmtiles_writes_through_a_symlink() {
    let temp_dir = tempdir().unwrap();
    let db_path = temp_dir.path().join("test.sqlite3");
    let real = temp_dir.path().join("real.pmtiles");
    let link = temp_dir.path().join("link.pmtiles");

    build_subcommand(&db_path, "import", &[TEST_DATA_DIR]).success();
    fs::write(&real, b"an earlier export").unwrap();
    std::os::unix::fs::symlink("real.pmtiles", &link).unwrap();

    // The archive goes to the file the link names, and the link stays one.
    build_subcommand(&db_path, "export", &[link.to_str().unwrap()]).success();
    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(&fs::read(&real).unwrap()[..7], b"PMTiles");
}

#[test]
fn test_export_pmtiles_with_empty_db() {
    let temp_dir = tempdir().unwrap();
    let db_path = temp_dir.path().join("test.sqlite3");
    let output_file = temp_dir.path().join("heatmap.pmtiles");

    // Ensure the DB exists, but doesn't actually contain any activities.
    build_subcommand(
        &db_path,
        "import",
        &[&format!("{}activities/no_track_data.tcx", TEST_DATA_DIR)],
    )
    .success();

    let assert = build_subcommand(&db_path, "export", &[output_file.to_str().unwrap()]);
    let result = assert.failure();
    let stderr = String::from_utf8_lossy(&result.get_output().stderr);
    assert!(stderr.contains("no activity data to export"), "{stderr}");
    assert!(!output_file.exists());
}

#[test]
fn test_render_derived_height_is_limited() {
    let temp_dir = tempdir().unwrap();
    let db_path = temp_dir.path().join("test.sqlite3");
    let output = temp_dir.path().join("view.png");

    build_subcommand(&db_path, "import", &[TEST_DATA_DIR]).success();

    // A sliver of a viewport: the height that keeps its aspect ratio at this
    // width is billions of pixels, which used to abort on allocation.
    build_subcommand(
        &db_path,
        "render",
        &[
            "--bounds=0,-85,0.0001,85",
            "--width=4",
            "--output",
            output.to_str().unwrap(),
        ],
    )
    .success();

    let png = fs::read(&output).unwrap();
    let height = u32::from_be_bytes(png[20..24].try_into().unwrap());
    assert_eq!(height, 65536);
}

#[test]
fn test_output_over_the_database_is_refused() {
    let temp_dir = tempdir().unwrap();
    let db_path = temp_dir.path().join("test.sqlite3");
    let db = db_path.to_str().unwrap();

    build_subcommand(&db_path, "import", &[TEST_DATA_DIR]).success();
    let count = get_activity_count(&db_path);
    assert!(count > 0);

    // Each of these used to empty or delete the database file.
    let commands: [(&str, &[&str]); 3] = [
        ("export", &[db, "--max-zoom", "4"]),
        ("tile", &["0/0/0", "--output", db]),
        ("render", &["--bounds=-180,-85,180,85", "--output", db]),
    ];
    for (subcommand, args) in commands {
        let result = build_subcommand(&db_path, subcommand, args).failure();
        let stderr = String::from_utf8_lossy(&result.get_output().stderr);
        assert!(stderr.contains("output path is the database"), "{stderr}");

        assert_eq!(get_activity_count(&db_path), count, "after {subcommand}");
    }
}

/// `file name => properties` for every activity, from `hotpot activities`.
fn get_properties(db_path: &Path) -> std::collections::HashMap<String, serde_json::Value> {
    let assert = build_subcommand(db_path, "activities", &[]);
    let result = assert.success();
    let output = String::from_utf8_lossy(&result.get_output().stdout).into_owned();

    output
        .lines()
        .map(|line| {
            let info: serde_json::Value = serde_json::from_str(line).expect("valid JSON");
            let file = info["file_name"].as_str().unwrap();
            let name = file.rsplit('/').next().unwrap().to_owned();
            (name, info["properties"].clone())
        })
        .collect()
}

#[test]
fn test_import_sets_activity_type() {
    let temp_dir = tempdir().unwrap();
    let db_path = temp_dir.path().join("test.sqlite3");

    build_subcommand(&db_path, "import", &[TEST_DATA_DIR]).success();

    let props = get_properties(&db_path);
    assert_eq!(props.len(), 3);
    assert_eq!(props["sample.fit"]["activity_type"], "cycling");
    assert_eq!(props["sample.fit"]["sport"], "cycling");
    assert_eq!(props["sample.tcx"]["activity_type"], "cycling");
    assert_eq!(props["sample.tcx"]["source_activity_type"], "Biking");
    assert_eq!(props["sample.gpx"]["activity_type"], "cycling");
    assert_eq!(props["sample.gpx"]["source_activity_type"], "ride");

    let count = |filter: &str| {
        let assert = build_subcommand(&db_path, "activities", &["--count", "--filter", filter]);
        let result = assert.success();
        let stdout = String::from_utf8_lossy(&result.get_output().stdout).into_owned();
        stdout.trim().parse::<usize>().expect("valid count")
    };
    assert_eq!(count("activity_type = cycling"), 3);
    assert_eq!(count("activity_type in [cycling, mountain_biking]"), 3);
    assert_eq!(count("source_activity_type = Biking"), 1);
}

#[test]
fn test_import_activity_type_option() {
    let temp_dir = tempdir().unwrap();
    let db_path = temp_dir.path().join("test.sqlite3");

    // One type for the whole run, including every track of a GPX file.
    build_subcommand(
        &db_path,
        "import",
        &[TEST_DATA_DIR, "--activity-type", "racing"],
    )
    .success();
    build_subcommand(
        &db_path,
        "import",
        &["tests/fixtures_multitrack/", "--activity-type", "Trail Run"],
    )
    .success();

    let props = get_properties(&db_path);
    assert_eq!(props.len(), 6);
    for name in ["sample.fit", "sample.gpx", "sample.tcx"] {
        assert_eq!(props[name]["activity_type"], "racing", "{name}");
    }
    for name in ["multi_track.gpx", "multi_track.gpx#2", "multi_track.gpx#5"] {
        assert_eq!(props[name]["activity_type"], "trail_running", "{name}");
    }

    // The type found in the file is kept.
    assert_eq!(props["sample.fit"]["source_activity_type"], "cycling");
    assert_eq!(props["sample.tcx"]["source_activity_type"], "Biking");

    // Already imported activities are skipped, with a warning saying so.
    let rerun = build_subcommand(
        &db_path,
        "import",
        &[TEST_DATA_DIR, "--activity-type", "hiking"],
    )
    .success();
    let stderr = String::from_utf8_lossy(&rerun.get_output().stderr).into_owned();
    assert!(
        stderr.contains("skipped 3 files or tracks which were already imported"),
        "{stderr}"
    );
    assert_eq!(get_properties(&db_path), props);
}

#[test]
fn test_import_activity_type_option_loses_to_csv() {
    let temp_dir = tempdir().unwrap();
    let db_path = temp_dir.path().join("test.sqlite3");

    // strava_export.csv gives every file a type.
    build_subcommand(
        &db_path,
        "import",
        &[
            TEST_DATA_DIR,
            "--join",
            &format!("{}/strava_export.csv", TEST_DATA_DIR),
            "--activity-type",
            "racing",
        ],
    )
    .success();

    let assert = build_subcommand(&db_path, "activities", &[]);
    let result = assert.success();
    let output = String::from_utf8_lossy(&result.get_output().stdout).into_owned();
    assert_eq!(output.matches(r#""activity_type":"cycling""#).count(), 1);
    assert_eq!(output.matches(r#""activity_type":"running""#).count(), 1);
    assert_eq!(output.matches(r#""activity_type":"workout""#).count(), 1);
    assert!(!output.contains("racing"), "{output}");
}

#[test]
fn test_import_activity_type_option_rejects_empty() {
    let temp_dir = tempdir().unwrap();
    let db_path = temp_dir.path().join("test.sqlite3");

    for value in ["", "  "] {
        let assert = build_subcommand(
            &db_path,
            "import",
            &[TEST_DATA_DIR, "--activity-type", value],
        )
        .failure();
        let stderr = String::from_utf8_lossy(&assert.get_output().stderr).into_owned();
        assert!(stderr.contains("activity type can't be empty"), "{stderr}");
    }
    assert!(!db_path.exists(), "nothing should have been imported");
}

#[test]
fn test_keep_virtual_activities() {
    let temp_dir = tempdir().unwrap();
    let db_path = temp_dir.path().join("test.sqlite3");
    let virtual_dir = format!("{}/activities/virtual/", TEST_DATA_DIR);

    // Skipped by default, then picked up once the flag is given.
    build_subcommand(&db_path, "import", &[TEST_DATA_DIR]).success();
    assert_eq!(get_activity_count(&db_path), 3);

    build_subcommand(&db_path, "import", &[TEST_DATA_DIR, "--keep-virtual"]).success();
    assert_eq!(get_activity_count(&db_path), 5);

    let props = get_properties(&db_path);
    assert_eq!(props["virtual-ride.fit"]["virtual"], true);
    assert_eq!(props["virtual-ride.fit"]["activity_type"], "cycling");
    assert_eq!(props["virtual_ride.gpx"]["virtual"], true);
    assert_eq!(props["virtual_ride.gpx"]["activity_type"], "cycling");
    assert_eq!(
        props["virtual_ride.gpx"]["source_activity_type"],
        "VirtualRide"
    );
    assert!(props["sample.fit"].get("virtual").is_none());

    let count = |filter: &str| {
        let assert = build_subcommand(&db_path, "activities", &["--count", "--filter", filter]);
        let result = assert.success();
        let stdout = String::from_utf8_lossy(&result.get_output().stdout).into_owned();
        stdout.trim().parse::<usize>().expect("valid count")
    };
    assert_eq!(count("virtual = true"), 2);
    assert_eq!(count("virtual != true"), 3);

    // They stay when a later import leaves the flag off.
    build_subcommand(&db_path, "import", &[&virtual_dir]).success();
    assert_eq!(get_activity_count(&db_path), 5);
}

#[test]
fn test_import_skips_duplicate_content() {
    let temp_dir = tempdir().unwrap();
    let db_path = temp_dir.path().join("test.sqlite3");

    // The same three files under other names, and in another directory.
    let data = temp_dir.path().join("data");
    fs::create_dir_all(data.join("copies")).unwrap();
    for name in ["sample.fit", "sample.gpx", "sample.tcx"] {
        let source = Path::new(TEST_DATA_DIR).join("activities").join(name);
        fs::copy(&source, data.join(name)).unwrap();
        fs::copy(&source, data.join("copies").join(format!("renamed-{name}"))).unwrap();
    }
    let data = data.to_str().unwrap();

    let import = || {
        let assert = build_subcommand(&db_path, "import", &[data]).success();
        let output = assert.get_output();
        let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&output.stderr));

        // Drop the color codes the log lines are full of.
        let mut plain = String::new();
        let mut chars = text.chars();
        while let Some(c) = chars.next() {
            if c == '\u{1b}' {
                chars.by_ref().find(|c| *c == 'm');
            } else {
                plain.push(c);
            }
        }
        plain
    };

    let output = import();
    assert!(output.contains("imported=3"), "{output}");
    assert!(output.contains("duplicates=3"), "{output}");
    assert!(output.contains("failed=0"), "{output}");
    assert!(output.contains("activities --duplicates"), "{output}");
    assert_eq!(get_activity_count(&db_path), 3);

    // Which copy is kept doesn't depend on the order the files were read in:
    // it's the one whose path sorts first.
    let assert = build_subcommand(&db_path, "activities", &["--duplicates"]).success();
    let listing = String::from_utf8_lossy(&assert.get_output().stdout).into_owned();
    let lines: Vec<serde_json::Value> = listing
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 3, "{listing}");
    for line in &lines {
        let skipped = line["file_name"].as_str().unwrap();
        let kept = line["duplicate_of"].as_str().unwrap();
        assert!(skipped.contains("/data/sample."), "{skipped}");
        assert!(kept.contains("/data/copies/renamed-sample."), "{kept}");
        assert_eq!(
            skipped.rsplit('.').next().unwrap(),
            kept.rsplit('.').next().unwrap()
        );
    }

    let assert = build_subcommand(&db_path, "activities", &["--duplicates", "--count"]);
    let count = String::from_utf8_lossy(&assert.success().get_output().stdout).into_owned();
    assert_eq!(count.trim(), "3");

    // Later runs skip all six, and change nothing.
    for _ in 0..3 {
        let output = import();
        assert!(output.contains("imported=0"), "{output}");
        assert!(output.contains("duplicates=0"), "{output}");
        assert_eq!(get_activity_count(&db_path), 3);
    }

    // `--reset` forgets the duplicates along with the activities.
    build_subcommand(&db_path, "import", &[data, "--reset"]).success();
    let assert = build_subcommand(&db_path, "activities", &["--duplicates", "--count"]);
    let count = String::from_utf8_lossy(&assert.success().get_output().stdout).into_owned();
    assert_eq!(count.trim(), "3");
    assert_eq!(get_activity_count(&db_path), 3);
}

#[test]
fn test_import_near_duplicates_option() {
    let temp_dir = tempdir().unwrap();
    let db_path = temp_dir.path().join("test.sqlite3");

    // A recording, and what another program's export of it looks like:
    // coordinates a hair off, and a point missing.
    let track = |scale: f64, skip: usize| {
        let mut xml = String::from("<gpx><trk><trkseg>\n");
        for i in 0..300 {
            if i == skip {
                continue;
            }
            let lat = (52.5 + i as f64 * 0.0001) * scale;
            let lon = 13.4 * scale;
            xml.push_str(&format!(
                "<trkpt lat=\"{lat:.8}\" lon=\"{lon:.8}\"><time>2024-05-01T10:{:02}:{:02}Z</time></trkpt>\n",
                i / 60,
                i % 60
            ));
        }
        xml.push_str("</trkseg></trk></gpx>\n");
        xml
    };

    let data = temp_dir.path().join("data");
    for dir in ["one", "two", "three"] {
        fs::create_dir_all(data.join(dir)).unwrap();
    }
    fs::write(data.join("one/original.gpx"), track(1.0, usize::MAX)).unwrap();
    fs::write(data.join("two/export.gpx"), track(1.0 + 4.7e-10, 150)).unwrap();
    fs::write(data.join("three/export.gpx"), track(1.0 + 4.7e-10, 100)).unwrap();
    let dir = |name: &str| data.join(name).to_str().unwrap().to_owned();
    let duplicate_count = || {
        let assert = build_subcommand(&db_path, "activities", &["--duplicates", "--count"]);
        let count = String::from_utf8_lossy(&assert.success().get_output().stdout).into_owned();
        count.trim().parse::<usize>().unwrap()
    };

    // Off by default: the export is another activity.
    build_subcommand(&db_path, "import", &[&dir("one")]).success();
    build_subcommand(&db_path, "import", &[&dir("two")]).success();
    assert_eq!(get_activity_count(&db_path), 2);
    assert_eq!(duplicate_count(), 0);

    // On, and it stays on for the runs after.
    build_subcommand(&db_path, "import", &["--near-duplicates", &dir("three")]).success();
    assert_eq!(get_activity_count(&db_path), 2);
    assert_eq!(duplicate_count(), 1);

    let assert = build_subcommand(&db_path, "activities", &["--duplicates"]).success();
    let listing = String::from_utf8_lossy(&assert.get_output().stdout).into_owned();
    let line: serde_json::Value = serde_json::from_str(listing.trim()).unwrap();
    assert_eq!(line["kind"], "near");
    assert!(
        line["file_name"]
            .as_str()
            .unwrap()
            .ends_with("three/export.gpx")
    );
    assert!(
        line["duplicate_of"]
            .as_str()
            .unwrap()
            .ends_with("one/original.gpx")
    );

    build_subcommand(&db_path, "import", &[&dir("one"), "--reset"]).success();
    build_subcommand(&db_path, "import", &[&dir("two")]).success();
    assert_eq!(get_activity_count(&db_path), 1);
    assert_eq!(duplicate_count(), 1);

    // And off again.
    build_subcommand(
        &db_path,
        "import",
        &[&dir("three"), "--near-duplicates=false"],
    )
    .success();
    assert_eq!(get_activity_count(&db_path), 2);
    assert_eq!(duplicate_count(), 1);
}
