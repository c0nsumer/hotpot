//! One vocabulary for the `activity_type` property.
//!
//! Every source spells activity types its own way: Strava has `Ride` and
//! `MountainBikeRide`, Garmin has `cycling` and `mountain_biking`, FIT files
//! have a `sport` and a `sub_sport`, and GPX `<type>` is free text. This
//! module maps the spellings it knows to one canonical name, and passes
//! anything else through unchanged so custom types ("Dog Walking") survive.
//!
//! Canonical names are lowercase `snake_case`, and match the FIT `sport` name
//! or the Garmin `typeKey` wherever one exists.
//!
//! To teach hotpot a new spelling, add it to [`ACTIVITY_TYPES`]. Databases
//! which already ran the `normalize_activity_types` migration only pick that
//! up for new imports. To apply it to stored activities too, add the
//! migration again at the end of `MIGRATIONS` in `db.rs` (it's idempotent).

use std::collections::HashMap;
use std::sync::LazyLock;

use serde_json::Value;

/// Property holding the canonical activity type.
pub const ACTIVITY_TYPE: &str = "activity_type";
/// Property holding the `activity_type` value which normalization (or
/// `import --activity-type`) replaced. Only written when the value changed.
pub const SOURCE_ACTIVITY_TYPE: &str = "source_activity_type";
/// Boolean property, `true` for virtual and indoor activities.
pub const VIRTUAL: &str = "virtual";

/// `(canonical name, other spellings)`.
///
/// Spellings are compared ignoring case and anything which isn't a letter or
/// a digit, so `MountainBikeRide`, `Mountain Bike Ride`, and
/// `mountain_bike_ride` are all the same spelling, and the canonical name
/// doesn't need listing. A spelling of the form `<sport> <sub_sport>` matches
/// that pair of FIT session fields. A FIT `sport` which has no entry for its
/// `sub_sport` falls back to the `sport` alone.
///
/// A spelling prefixed with `virtual` or `indoor` needs no entry either: see
/// [`normalize`].
const ACTIVITY_TYPES: &[(&str, &[&str])] = &[
    // Cycling
    (
        "cycling",
        &["ride", "bike", "bike ride", "biking", "bicycling"],
    ),
    (
        "road_cycling",
        &["road ride", "road bike", "road biking", "cycling road"],
    ),
    (
        "mountain_biking",
        &[
            "mountain bike ride",
            "mountain bike",
            "mtb",
            "enduro mtb",
            "downhill biking",
            "cycling mountain",
            "cycling downhill",
        ],
    ),
    (
        "gravel_cycling",
        &[
            "gravel ride",
            "gravel",
            "gravel bike",
            "gravel biking",
            "cycling gravel_cycling",
        ],
    ),
    ("cyclocross", &["cx", "cycling cyclocross"]),
    (
        "e_biking",
        &[
            "e-bike ride",
            "e-bike",
            "e-bike fitness",
            "electric bike",
            "cycling e_bike_fitness",
        ],
    ),
    (
        "e_mountain_biking",
        &[
            "e-mountain bike ride",
            "e-mountain bike",
            "e-bike mountain",
            "e-mtb",
            "cycling e_bike_mountain",
            "e_biking mountain",
        ],
    ),
    ("bmx", &["cycling bmx"]),
    ("track_cycling", &["cycling track_cycling"]),
    ("recumbent_cycling", &["recumbent", "cycling recumbent"]),
    ("handcycling", &["handcycle", "cycling hand_cycling"]),
    // On foot
    (
        "running",
        &["run", "jog", "jogging", "street running", "running street"],
    ),
    ("trail_running", &["trail run", "running trail"]),
    ("track_running", &["track run", "running track"]),
    (
        "walking",
        &[
            "walk",
            "casual walking",
            "speed walking",
            // rubiTrack has one type for both. Walking is the general one.
            "walking/hiking",
        ],
    ),
    ("hiking", &["hike"]),
    ("mountaineering", &[]),
    ("rock_climbing", &["rock climb"]),
    ("snowshoeing", &["snowshoe"]),
    // Snow and ice
    (
        "alpine_skiing",
        &[
            "alpine ski",
            "downhill skiing",
            "resort skiing",
            "resort_skiing_snowboarding_ws",
        ],
    ),
    (
        "backcountry_skiing",
        &[
            "backcountry ski",
            "backcountry_skiing_snowboarding_ws",
            "alpine_skiing backcountry",
        ],
    ),
    (
        "cross_country_skiing",
        &[
            "nordic ski",
            "nordic skiing",
            "xc ski",
            "xc skiing",
            "cross_country_skiing_ws",
            "skate_skiing_ws",
        ],
    ),
    ("snowboarding", &["snowboard"]),
    ("ice_skating", &["ice skate"]),
    // Wheels
    ("inline_skating", &["inline skate", "rollerblading"]),
    ("roller_skiing", &["roller ski"]),
    ("skateboarding", &["skateboard"]),
    ("wheelchair", &[]),
    // Water
    (
        "swimming",
        &["swim", "lap swimming", "swimming lap_swimming"],
    ),
    (
        "open_water_swimming",
        &["open water", "open water swim", "swimming open_water"],
    ),
    ("rowing", &["row"]),
    ("kayaking", &["kayak"]),
    ("canoeing", &["canoe"]),
    (
        "stand_up_paddleboarding",
        &["stand up paddling", "sup", "stand_up_paddleboarding_v2"],
    ),
    ("sailing", &["sail", "sailing_v2"]),
    ("boating", &["boat", "boating_v2"]),
    ("surfing", &["surf", "surfing_v2"]),
    ("windsurfing", &["windsurf"]),
    ("kitesurfing", &["kitesurf", "kiteboarding"]),
    // Everything else
    ("golf", &[]),
    ("horseback_riding", &["horse riding"]),
    ("workout", &[]),
    ("other", &[]),
];

/// Spellings of virtual and indoor activities which the `virtual` / `indoor`
/// prefix rule in [`normalize`] doesn't cover: `(spelling, canonical name)`.
const VIRTUAL_ACTIVITY_TYPES: &[(&str, &str)] = &[
    ("treadmill", "running"),
    ("treadmill running", "running"),
    ("running treadmill", "running"),
];

/// Longest spelling worth looking up. Nothing in the table comes close.
const MAX_KEY_LEN: usize = 64;

struct Known {
    canonical: &'static str,
    is_virtual: bool,
}

static LOOKUP: LazyLock<HashMap<String, Known>> = LazyLock::new(|| {
    let mut map = HashMap::new();

    for (canonical, spellings) in ACTIVITY_TYPES {
        for spelling in std::iter::once(canonical).chain(spellings.iter()) {
            let known = Known {
                canonical,
                is_virtual: false,
            };
            map.insert(lookup_key(spelling), known);
        }
    }

    for (spelling, canonical) in VIRTUAL_ACTIVITY_TYPES {
        let known = Known {
            canonical,
            is_virtual: true,
        };
        map.insert(lookup_key(spelling), known);
    }

    map
});

/// What spellings are compared by: lowercase letters and digits only.
fn lookup_key(spelling: &str) -> String {
    spelling
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn lookup(key: &str) -> Option<&'static Known> {
    if key.len() > MAX_KEY_LEN {
        return None;
    }
    LOOKUP.get(key)
}

#[derive(Debug, Clone, PartialEq)]
pub struct ActivityType {
    /// Canonical name, or the trimmed input if the spelling isn't known.
    pub name: String,
    /// Whether the spelling says the activity was virtual or indoors.
    pub is_virtual: bool,
    /// Whether the spelling was found in the table.
    known: bool,
}

/// Map one source spelling to its canonical activity type.
///
/// - A known spelling gives its canonical name: `Ride` is `cycling`.
/// - A known spelling prefixed with `virtual` or `indoor` gives the same
///   name, flagged as virtual: `VirtualRide` and `indoor_cycling` are both
///   `cycling`.
/// - Anything else is passed through trimmed, in its original case. It is
///   still flagged as virtual if it has one of those prefixes.
/// - A blank value has no type.
pub fn normalize(raw: &str) -> Option<ActivityType> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    let key = lookup_key(trimmed);
    if let Some(known) = lookup(&key) {
        return Some(ActivityType {
            name: known.canonical.to_owned(),
            is_virtual: known.is_virtual,
            known: true,
        });
    }

    let rest = key
        .strip_prefix("virtual")
        .or_else(|| key.strip_prefix("indoor"));
    match rest.map(lookup) {
        Some(Some(known)) => Some(ActivityType {
            name: known.canonical.to_owned(),
            is_virtual: true,
            known: true,
        }),
        is_prefixed => Some(ActivityType {
            name: trimmed.to_owned(),
            is_virtual: is_prefixed.is_some(),
            known: false,
        }),
    }
}

/// Activity type from the `sport` and `sub_sport` fields of a FIT session.
///
/// The pair is looked up first (`cycling` + `mountain` is `mountain_biking`),
/// then the `sport` alone. A `generic` sport has no type.
pub fn from_fit(sport: &str, sub_sport: Option<&str>) -> Option<ActivityType> {
    if lookup_key(sport) == "generic" {
        return None;
    }

    let sub_sport = sub_sport.filter(|sub| !sub.trim().is_empty());
    let is_virtual = sub_sport
        .and_then(normalize)
        .is_some_and(|sub| sub.is_virtual);

    let pair = sub_sport
        .map(|sub| lookup_key(&format!("{sport} {sub}")))
        .and_then(|key| lookup(&key))
        .map(|known| ActivityType {
            name: known.canonical.to_owned(),
            is_virtual: known.is_virtual,
            known: true,
        });

    let mut ty = pair.or_else(|| normalize(sport))?;
    ty.is_virtual |= is_virtual;
    Some(ty)
}

/// The properties an activity's type is worked out from.
#[derive(Debug, Default, Clone, Copy)]
pub struct TypeFields<'a> {
    /// Current `activity_type`, as set by the source.
    pub activity_type: Option<&'a str>,
    /// Strava's `sport_type`, which is more specific than its `type`
    /// (`GravelRide` rather than `Ride`).
    pub sport_type: Option<&'a str>,
    /// FIT session `sport`.
    pub sport: Option<&'a str>,
    /// FIT session `sub_sport`.
    pub sub_sport: Option<&'a str>,
    /// Whether `virtual` is already `true`.
    pub is_virtual: bool,
}

/// The property changes which give an activity its canonical type. Empty
/// when there's nothing to change, which is always so for the result of a
/// previous call.
///
/// - An `activity_type` wins over the FIT fields. If normalizing changes it,
///   the original goes to `source_activity_type`.
/// - A known `sport_type` is used in place of an `activity_type` which is
///   missing or still in a source spelling, as it's the more specific of the
///   two. A canonical or unknown `activity_type` is never overridden.
/// - With neither, the type comes from `sport` and `sub_sport`. Those stay
///   stored as they are, so there's no `source_activity_type`.
/// - `virtual` is set to `true` when the spelling says so. It's never unset.
pub fn changes(fields: TypeFields) -> Vec<(&'static str, Value)> {
    let current = fields.activity_type.filter(|ty| !ty.trim().is_empty());
    let from_sport_type = || fields.sport_type.and_then(normalize).filter(|ty| ty.known);

    let resolved = match current.and_then(|cur| Some((cur, normalize(cur)?))) {
        Some((cur, ty)) if ty.name == cur => Some(ty),
        Some((_, ty)) => Some(match from_sport_type() {
            Some(specific) => ActivityType {
                is_virtual: specific.is_virtual || ty.is_virtual,
                ..specific
            },
            None => ty,
        }),
        None => from_sport_type().or_else(|| from_fit(fields.sport?, fields.sub_sport)),
    };

    let mut changes = vec![];
    let Some(ty) = resolved else {
        return changes;
    };

    if ty.is_virtual && !fields.is_virtual {
        changes.push((VIRTUAL, Value::Bool(true)));
    }

    if current != Some(ty.name.as_str()) {
        if let Some(original) = current {
            changes.push((SOURCE_ACTIVITY_TYPE, Value::String(original.to_owned())));
        }
        changes.push((ACTIVITY_TYPE, Value::String(ty.name)));
    }

    changes
}

/// Give an activity's properties their canonical `activity_type`. See
/// [`changes`]. An `activity_type` which isn't a string is left alone.
pub fn apply(properties: &mut HashMap<String, Value>) {
    if properties
        .get(ACTIVITY_TYPE)
        .is_some_and(|ty| !ty.is_string())
    {
        return;
    }

    let text = |key: &str| properties.get(key).and_then(Value::as_str);
    let changes = changes(TypeFields {
        activity_type: text(ACTIVITY_TYPE),
        sport_type: text("sport_type"),
        sport: text("sport"),
        sub_sport: text("sub_sport"),
        is_virtual: properties.get(VIRTUAL) == Some(&Value::Bool(true)),
    });

    for (key, value) in changes {
        properties.insert(key.to_owned(), value);
    }
}

/// Set the activity type to the user's explicit choice, whatever the source
/// said. The choice goes through [`normalize`] too.
///
/// A type which this replaces is kept in `source_activity_type`, unless
/// that already holds the source's original spelling.
pub fn set(properties: &mut HashMap<String, Value>, activity_type: &str) {
    let Some(ty) = normalize(activity_type) else {
        return;
    };

    apply(properties);

    let detected = properties.insert(ACTIVITY_TYPE.to_owned(), Value::String(ty.name.clone()));
    if let Some(detected) = detected
        && detected.as_str() != Some(ty.name.as_str())
    {
        properties
            .entry(SOURCE_ACTIVITY_TYPE.to_owned())
            .or_insert(detected);
    }

    if ty.is_virtual {
        properties.insert(VIRTUAL.to_owned(), Value::Bool(true));
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn name(raw: &str) -> String {
        normalize(raw).expect("a type").name
    }

    fn props(value: Value) -> HashMap<String, Value> {
        serde_json::from_value(value).unwrap()
    }

    fn applied(value: Value) -> Value {
        let mut properties = props(value);
        apply(&mut properties);
        serde_json::to_value(properties).unwrap()
    }

    #[test]
    fn table_has_no_conflicting_spellings() {
        let mut seen: HashMap<String, &str> = HashMap::new();
        let spellings = ACTIVITY_TYPES
            .iter()
            .flat_map(|(canonical, spellings)| {
                std::iter::once(canonical)
                    .chain(spellings.iter())
                    .map(move |s| (*s, *canonical))
            })
            .chain(VIRTUAL_ACTIVITY_TYPES.iter().copied());

        for (spelling, canonical) in spellings {
            let key = lookup_key(spelling);
            assert!(!key.is_empty(), "{spelling:?} has an empty key");
            assert!(key.len() <= MAX_KEY_LEN, "{spelling:?} is too long");
            if let Some(other) = seen.insert(key, canonical) {
                assert_eq!(other, canonical, "{spelling:?} maps to two types");
            }
        }
    }

    #[test]
    fn canonical_names_are_snake_case() {
        for (canonical, _) in ACTIVITY_TYPES {
            assert!(
                canonical
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c == '_'),
                "{canonical}"
            );
        }
        for (_, canonical) in VIRTUAL_ACTIVITY_TYPES {
            assert!(ACTIVITY_TYPES.iter().any(|(c, _)| c == canonical));
        }
    }

    #[test]
    fn every_spelling_maps_to_its_canonical_name() {
        for (canonical, spellings) in ACTIVITY_TYPES {
            assert_eq!(name(canonical), *canonical);
            assert!(!normalize(canonical).unwrap().is_virtual);

            for spelling in *spellings {
                assert_eq!(name(spelling), *canonical, "{spelling:?}");

                // However it's cased, spaced, or separated.
                let variants = [
                    spelling.to_uppercase(),
                    format!("  {spelling}\t\n"),
                    spelling.replace([' ', '_', '-'], ""),
                    spelling.replace([' ', '-'], "_"),
                    spelling.replace(['_', '-'], " "),
                ];
                for variant in variants {
                    assert_eq!(name(&variant), *canonical, "{variant:?}");
                }
            }
        }

        for (spelling, canonical) in VIRTUAL_ACTIVITY_TYPES {
            let ty = normalize(spelling).unwrap();
            assert_eq!((ty.name.as_str(), ty.is_virtual), (*canonical, true));
        }
    }

    #[test]
    fn source_spellings() {
        let cases = [
            // Strava `type` and `sport_type`
            ("Ride", "cycling"),
            ("MountainBikeRide", "mountain_biking"),
            ("GravelRide", "gravel_cycling"),
            ("EBikeRide", "e_biking"),
            ("EMountainBikeRide", "e_mountain_biking"),
            ("Run", "running"),
            ("TrailRun", "trail_running"),
            ("Walk", "walking"),
            ("Hike", "hiking"),
            ("NordicSki", "cross_country_skiing"),
            ("AlpineSki", "alpine_skiing"),
            ("BackcountrySki", "backcountry_skiing"),
            ("StandUpPaddling", "stand_up_paddleboarding"),
            ("Swim", "swimming"),
            ("Workout", "workout"),
            // Strava export CSV
            ("Mountain Bike Ride", "mountain_biking"),
            ("Gravel Ride", "gravel_cycling"),
            ("E-Bike Ride", "e_biking"),
            ("E-Mountain Bike Ride", "e_mountain_biking"),
            ("Trail Run", "trail_running"),
            // Garmin `typeKey`
            ("cycling", "cycling"),
            ("road_biking", "road_cycling"),
            ("mountain_biking", "mountain_biking"),
            ("gravel_cycling", "gravel_cycling"),
            ("e_bike_fitness", "e_biking"),
            ("e_bike_mountain", "e_mountain_biking"),
            ("trail_running", "trail_running"),
            ("street_running", "running"),
            ("casual_walking", "walking"),
            ("open_water_swimming", "open_water_swimming"),
            // rubiTrack
            ("Biking", "cycling"),
            ("Mountain Biking", "mountain_biking"),
            ("E-Mountain Biking", "e_mountain_biking"),
            ("Walking/Hiking", "walking"),
            // TCX `Sport`
            ("Running", "running"),
            ("Other", "other"),
        ];

        for (raw, canonical) in cases {
            let ty = normalize(raw).unwrap();
            assert_eq!(ty.name, canonical, "{raw:?}");
            assert!(!ty.is_virtual, "{raw:?}");
        }
    }

    #[test]
    fn unknown_values_pass_through() {
        for raw in [
            "Dog Walking",
            "Racing",
            "racing",
            "Übung",
            "骑行",
            "a/b",
            "0",
        ] {
            let ty = normalize(raw).unwrap();
            assert_eq!(ty.name, raw);
            assert!(!ty.is_virtual);
        }

        // Trimmed, but otherwise as written.
        assert_eq!(name("  Dog  Walking \n"), "Dog  Walking");
    }

    #[test]
    fn blank_values_have_no_type() {
        for raw in ["", " ", "\t\n", "\u{a0}"] {
            assert_eq!(normalize(raw), None, "{raw:?}");
        }
    }

    #[test]
    fn punctuation_only_values_pass_through() {
        // The lookup key is empty, which must not match anything.
        assert_eq!(name("---"), "---");
        assert_eq!(name("/"), "/");
    }

    #[test]
    fn very_long_values_pass_through() {
        let long = "Ride".repeat(100_000);
        assert_eq!(name(&long), long);

        // Even when what's left after ignoring punctuation is a known one.
        let padded = format!("r{}ide", "-".repeat(1_000_000));
        assert_eq!(name(&padded), "cycling");

        let long_virtual = format!("virtual{}", "x".repeat(100_000));
        let ty = normalize(&long_virtual).unwrap();
        assert_eq!(ty.name, long_virtual);
        assert!(ty.is_virtual);
    }

    #[test]
    fn virtual_spellings() {
        let cases = [
            ("VirtualRide", "cycling"),
            ("Virtual Ride", "cycling"),
            ("virtual_ride", "cycling"),
            ("VirtualRun", "running"),
            ("VirtualRow", "rowing"),
            ("indoor_cycling", "cycling"),
            ("indoor_running", "running"),
            ("indoor_rowing", "rowing"),
            ("Indoor Walking", "walking"),
            ("treadmill_running", "running"),
            // Unknown ones keep their spelling, but are still virtual.
            ("indoor_cardio", "indoor_cardio"),
            ("Virtual Reality", "Virtual Reality"),
            ("virtual_activity", "virtual_activity"),
            ("Virtual", "Virtual"),
        ];

        for (raw, canonical) in cases {
            let ty = normalize(raw).unwrap();
            assert_eq!(ty.name, canonical, "{raw:?}");
            assert!(ty.is_virtual, "{raw:?}");
        }
    }

    #[test]
    fn normalizing_is_idempotent() {
        let mut inputs: Vec<String> = ACTIVITY_TYPES
            .iter()
            .flat_map(|(canonical, spellings)| std::iter::once(canonical).chain(spellings.iter()))
            .map(|s| s.to_string())
            .collect();
        inputs.extend(
            [
                "Dog Walking",
                " Racing ",
                "VirtualRide",
                "indoor_cardio",
                "Virtual",
                "---",
                "treadmill",
            ]
            .map(String::from),
        );

        for raw in inputs {
            let once = normalize(&raw).unwrap();
            let twice = normalize(&once.name).unwrap();
            assert_eq!(once.name, twice.name, "{raw:?}");
        }
    }

    #[test]
    fn fit_sport_and_sub_sport() {
        let cases = [
            ("cycling", None, "cycling", false),
            ("cycling", Some("generic"), "cycling", false),
            ("cycling", Some("road"), "road_cycling", false),
            ("cycling", Some("mountain"), "mountain_biking", false),
            ("cycling", Some("downhill"), "mountain_biking", false),
            ("cycling", Some("gravel_cycling"), "gravel_cycling", false),
            ("cycling", Some("cyclocross"), "cyclocross", false),
            ("cycling", Some("e_bike_fitness"), "e_biking", false),
            (
                "cycling",
                Some("e_bike_mountain"),
                "e_mountain_biking",
                false,
            ),
            ("cycling", Some("commuting"), "cycling", false),
            ("cycling", Some("indoor_cycling"), "cycling", true),
            ("cycling", Some("virtual_activity"), "cycling", true),
            ("e_biking", Some("generic"), "e_biking", false),
            ("e_biking", Some("mountain"), "e_mountain_biking", false),
            ("running", Some("generic"), "running", false),
            ("running", Some("street"), "running", false),
            ("running", Some("trail"), "trail_running", false),
            ("running", Some("track"), "track_running", false),
            ("running", Some("treadmill"), "running", true),
            ("running", Some("indoor_running"), "running", true),
            ("running", Some("virtual_activity"), "running", true),
            ("walking", Some("casual_walking"), "walking", false),
            ("walking", Some("indoor_walking"), "walking", true),
            ("hiking", Some("generic"), "hiking", false),
            ("rowing", Some("indoor_rowing"), "rowing", true),
            ("swimming", Some("open_water"), "open_water_swimming", false),
            ("swimming", Some("lap_swimming"), "swimming", false),
            (
                "alpine_skiing",
                Some("backcountry"),
                "backcountry_skiing",
                false,
            ),
            (
                "cross_country_skiing",
                Some("skate_skiing"),
                "cross_country_skiing",
                false,
            ),
            ("snowshoeing", None, "snowshoeing", false),
            ("boating", Some(""), "boating", false),
            // Sports without an entry keep the FIT name.
            (
                "fitness_equipment",
                Some("generic"),
                "fitness_equipment",
                false,
            ),
            ("paddling", None, "paddling", false),
        ];

        for (sport, sub_sport, canonical, is_virtual) in cases {
            let ty = from_fit(sport, sub_sport).unwrap();
            assert_eq!(ty.name, canonical, "{sport} {sub_sport:?}");
            assert_eq!(ty.is_virtual, is_virtual, "{sport} {sub_sport:?}");
        }

        assert_eq!(from_fit("generic", None), None);
        assert_eq!(from_fit("generic", Some("generic")), None);
        assert_eq!(from_fit("", Some("mountain")), None);
        assert_eq!(from_fit("  ", None), None);
    }

    #[test]
    fn apply_normalizes_and_keeps_the_original() {
        assert_eq!(
            applied(json!({"activity_type": "Ride", "x": 1})),
            json!({"activity_type": "cycling", "source_activity_type": "Ride", "x": 1})
        );

        // Any difference from the stored string counts, including case.
        assert_eq!(
            applied(json!({"activity_type": "Hiking "})),
            json!({"activity_type": "hiking", "source_activity_type": "Hiking "})
        );
        assert_eq!(
            applied(json!({"activity_type": " Dog Walking"})),
            json!({"activity_type": "Dog Walking", "source_activity_type": " Dog Walking"})
        );
    }

    #[test]
    fn apply_leaves_unchanged_values_alone() {
        for value in [
            json!({}),
            json!({"x": 1}),
            json!({"activity_type": "cycling"}),
            json!({"activity_type": "Dog Walking"}),
            json!({"activity_type": "cycling", "source_activity_type": "Ride"}),
            json!({"activity_type": "cycling", "sport": "running"}),
            json!({"activity_type": ""}),
            json!({"activity_type": "   "}),
            json!({"sport": "generic"}),
            json!({"sub_sport": "mountain"}),
        ] {
            assert_eq!(applied(value.clone()), value);
        }
    }

    #[test]
    fn apply_ignores_non_string_values() {
        for ty in [
            json!(null),
            json!(7),
            json!(1.5),
            json!(true),
            json!(["Ride"]),
            json!({"a": 1}),
        ] {
            let value = json!({"activity_type": ty, "sport": "cycling", "sport_type": "Ride"});
            assert_eq!(applied(value.clone()), value);
        }

        // Non-string FIT fields can't name a type.
        for sport in [json!(null), json!(2), json!(false), json!(["cycling"])] {
            let value = json!({"sport": sport, "sub_sport": 3, "sport_type": 4});
            assert_eq!(applied(value.clone()), value);
        }
    }

    #[test]
    fn apply_derives_from_fit_fields() {
        assert_eq!(
            applied(json!({"sport": "cycling", "sub_sport": "mountain"})),
            json!({"sport": "cycling", "sub_sport": "mountain", "activity_type": "mountain_biking"})
        );
        assert_eq!(
            applied(json!({"sport": "walking"})),
            json!({"sport": "walking", "activity_type": "walking"})
        );

        // A blank type is the same as none.
        assert_eq!(
            applied(json!({"activity_type": " ", "sport": "hiking"})),
            json!({"sport": "hiking", "activity_type": "hiking"})
        );

        // An explicit type wins over the FIT fields.
        assert_eq!(
            applied(json!({"activity_type": "Run", "sport": "cycling"})),
            json!({"activity_type": "running", "source_activity_type": "Run", "sport": "cycling"})
        );
    }

    #[test]
    fn apply_prefers_a_known_sport_type() {
        // Strava: `type` is Ride, `sport_type` says which kind.
        assert_eq!(
            applied(json!({"activity_type": "Ride", "sport_type": "GravelRide"})),
            json!({
                "activity_type": "gravel_cycling",
                "source_activity_type": "Ride",
                "sport_type": "GravelRide"
            })
        );
        assert_eq!(
            applied(json!({"sport_type": "TrailRun"})),
            json!({"activity_type": "trail_running", "sport_type": "TrailRun"})
        );

        // Not when it's unknown, or when the type is already settled.
        assert_eq!(
            applied(json!({"activity_type": "Ride", "sport_type": "Pickleball"})),
            json!({
                "activity_type": "cycling",
                "source_activity_type": "Ride",
                "sport_type": "Pickleball"
            })
        );
        for ty in ["hiking", "Dog Walking"] {
            let value = json!({"activity_type": ty, "sport_type": "GravelRide"});
            assert_eq!(applied(value.clone()), value);
        }
    }

    #[test]
    fn apply_tags_virtual_activities() {
        assert_eq!(
            applied(json!({"activity_type": "VirtualRide"})),
            json!({
                "activity_type": "cycling",
                "source_activity_type": "VirtualRide",
                "virtual": true
            })
        );
        assert_eq!(
            applied(json!({"activity_type": "Ride", "sport_type": "VirtualRide"}))["virtual"],
            json!(true)
        );
        assert_eq!(
            applied(json!({"sport": "cycling", "sub_sport": "virtual_activity"})),
            json!({
                "sport": "cycling",
                "sub_sport": "virtual_activity",
                "activity_type": "cycling",
                "virtual": true
            })
        );

        // Never unset, and not rewritten when already there.
        let value = json!({"activity_type": "cycling", "virtual": true});
        assert_eq!(applied(value.clone()), value);
        let value = json!({"activity_type": "cycling", "virtual": false});
        assert_eq!(applied(value.clone()), value);
    }

    #[test]
    fn apply_is_idempotent() {
        for value in [
            json!({"activity_type": "Ride"}),
            json!({"activity_type": "Ride", "sport_type": "GravelRide"}),
            json!({"activity_type": " Racing "}),
            json!({"activity_type": "VirtualRide"}),
            json!({"activity_type": "indoor_cardio"}),
            json!({"sport": "cycling", "sub_sport": "indoor_cycling"}),
            json!({"sport": "running", "sub_sport": "trail"}),
            json!({"sport_type": "EMountainBikeRide"}),
            json!({"activity_type": "Walking/Hiking", "sport": "hiking"}),
        ] {
            let once = applied(value.clone());
            assert_ne!(once, value);
            assert_eq!(applied(once.clone()), once, "{value}");
        }
    }

    #[test]
    fn set_overrides_and_keeps_what_it_replaced() {
        let set_on = |value: Value, ty: &str| {
            let mut properties = props(value);
            set(&mut properties, ty);
            serde_json::to_value(properties).unwrap()
        };

        // Nothing detected: nothing to keep.
        assert_eq!(
            set_on(json!({}), "racing"),
            json!({"activity_type": "racing"})
        );

        // Detected from FIT fields.
        assert_eq!(
            set_on(json!({"sport": "cycling"}), "racing"),
            json!({"sport": "cycling", "activity_type": "racing", "source_activity_type": "cycling"})
        );

        // A source spelling: its original is what's kept.
        assert_eq!(
            set_on(json!({"activity_type": "Ride"}), "Dog Walking"),
            json!({"activity_type": "Dog Walking", "source_activity_type": "Ride"})
        );

        // The choice is normalized too.
        assert_eq!(
            set_on(json!({"activity_type": "hiking"}), " Trail Run "),
            json!({"activity_type": "trail_running", "source_activity_type": "hiking"})
        );

        // Same as what was detected: no original to keep.
        assert_eq!(
            set_on(json!({"sport": "cycling"}), "Ride"),
            json!({"sport": "cycling", "activity_type": "cycling"})
        );

        assert_eq!(
            set_on(json!({"sport": "running"}), "VirtualRide"),
            json!({
                "sport": "running",
                "activity_type": "cycling",
                "source_activity_type": "running",
                "virtual": true
            })
        );

        // Blank does nothing, and the result is stable under `apply`.
        assert_eq!(
            set_on(json!({"sport": "cycling"}), "  "),
            json!({"sport": "cycling"})
        );
        let value = set_on(
            json!({"sport": "cycling", "sport_type": "GravelRide"}),
            "racing",
        );
        assert_eq!(applied(value.clone()), value);
        assert_eq!(value["activity_type"], "racing");
    }
}
