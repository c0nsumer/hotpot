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
            "activity_type in [ride, run]",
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
