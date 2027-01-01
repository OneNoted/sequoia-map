use chrono::{DateTime, TimeDelta, Utc};
use sequoia_shared::{GuildRef, Region as Place, Territory, TerritoryMap, TerritoryRuntimeData};

use super::label::{Label, Words};
use super::*;

const ASSETS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../client/public");

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2027-01-01T20:00:30Z")
        .expect("time")
        .to_utc()
}

fn land(guild: &str, start: [i32; 2], links: &[&str]) -> Territory {
    Territory {
        guild: GuildRef {
            uuid: format!("{guild}-uuid"),
            name: guild.to_string(),
            prefix: guild[..3].to_string(),
            color: Some((40, 24, 60)),
        },
        acquired: now() - TimeDelta::hours(5),
        location: Place {
            start,
            end: [start[0] + 99, start[1] + 99],
        },
        resources: Default::default(),
        connections: links.iter().map(|link| (*link).to_string()).collect(),
        runtime: None,
    }
}

fn world() -> World {
    let mut centre = land("Sequoia", [0, -2000], &["B", "C"]);
    centre.runtime = Some(TerritoryRuntimeData {
        headquarters: Some(true),
        ..Default::default()
    });
    let lands = TerritoryMap::from([
        ("A".to_string(), centre),
        ("B".to_string(), land("Sequoia", [104, -2000], &["A", "D"])),
        ("C".to_string(), land("Avicia", [0, -1896], &["A"])),
        ("D".to_string(), land("Sequoia", [600, -2000], &["B", "E"])),
        ("E".to_string(), land("Sequoia", [900, -2000], &["D", "F"])),
        ("F".to_string(), land("Sequoia", [1200, -2000], &["E"])),
    ]);
    World::new(&lands, now())
}

#[test]
fn a_dark_guild_colour_becomes_readable_and_a_light_one_stays() {
    let light =
        |[r, g, b]: [u8; 3]| 0.2126 * f32::from(r) + 0.7152 * f32::from(g) + 0.0722 * f32::from(b);
    assert!(light(readable([40, 24, 60])) >= 109.0);
    assert_eq!(readable([58, 38, 81]), [141, 92, 196]);
    assert_eq!(readable([148, 254, 188]), [148, 254, 188]);
}

#[test]
fn a_label_stays_inside_its_territory_or_is_left_out() {
    let assets = Assets::load(std::path::Path::new(ASSETS)).expect("assets");
    let label = Label {
        crown: None,
        lines: vec![Words {
            text: "SEQ".to_string(),
            face: &assets.bold,
            cell: 2,
            ink: tint([255, 255, 255], 1.0),
        }],
    };
    let room = Rect::from_xywh(100.0, 50.0, 90.0, 60.0).expect("room");
    let spot = label.within(room, |_| true).expect("spot");
    assert!(room.intersect(&spot) == Some(spot), "{spot:?}");
    let busy = |other: Rect| lands::apart(spot, other);
    let moved = label.within(room, busy).expect("another spot");
    assert!(
        room.intersect(&moved) == Some(moved) && lands::apart(spot, moved),
        "{moved:?}"
    );
    let small = Rect::from_xywh(0.0, 0.0, 30.0, 12.0).expect("small");
    assert!(label.within(small, |_| true).is_none());
}

#[test]
fn a_connection_far_away_ends_at_the_edge_of_the_picture() {
    let open = Rect::from_ltrb(372.0, 6.0, 1018.0, 334.0).expect("open");
    let (x, y) = closeup::inside((700.0, 176.0), (700.0, -900.0), open);
    assert!((x - 700.0).abs() < 0.1 && (y - 14.0).abs() < 0.1, "{x} {y}");
    assert_eq!(
        closeup::inside((700.0, 176.0), (760.0, 200.0), open),
        (760.0, 200.0)
    );
}

#[test]
fn a_name_wraps_between_words_and_never_inside_one() {
    let assets = Assets::load(std::path::Path::new(ASSETS)).expect("assets");
    let wrap = |room| label::wrapped("Forgotten Path", &assets.regular, 2, room);
    assert_eq!(wrap(400.0).expect("one line"), ["Forgotten Path"]);
    assert_eq!(wrap(110.0).expect("two lines"), ["Forgotten", "Path"]);
    assert!(wrap(60.0).is_none());
}

#[tokio::test]
async fn both_boards_are_drawn_and_kept_until_the_world_changes() {
    let boards = Boards::new(ASSETS);
    boards.warm().await;
    for subject in [Subject::Everything, Subject::Around(0)] {
        let first = boards.draw(world(), subject).await.expect("board");
        assert_eq!(first[..3], [0xff, 0xd8, 0xff]);
        let again = boards.draw(world(), subject).await.expect("board");
        assert_eq!(first.as_ptr(), again.as_ptr());
    }
    assert_eq!(boards.shared.kept.lock().expect("kept").len(), 2);
    let later = World {
        as_of: now() + TimeDelta::minutes(5),
        ..world()
    };
    boards
        .draw(later, Subject::Everything)
        .await
        .expect("board");
    assert_eq!(boards.shared.kept.lock().expect("kept").len(), 1);
}

#[tokio::test]
#[ignore = "needs BOARD_STATE and BOARD_OUT"]
async fn draw_a_saved_state() {
    let text = std::fs::read(std::env::var("BOARD_STATE").expect("state")).expect("file");
    let live: sequoia_shared::LiveState = serde_json::from_slice(&text).expect("json");
    let out = PathBuf::from(std::env::var("BOARD_OUT").expect("out"));
    let boards = Boards::new(ASSETS);
    boards.warm().await;
    let world = World::new(&live.territories, now());
    let names = std::env::var("BOARD_NAMES").unwrap_or_default();
    let mut subjects = vec![("everything".to_string(), Subject::Everything)];
    for name in names.split(',').filter(|name| !name.is_empty()) {
        let at = world.find(name).expect("territory");
        subjects.push((name.replace(' ', "-"), Subject::Around(at)));
    }
    for (name, subject) in subjects {
        let started = Instant::now();
        let bytes = boards.draw(world.clone(), subject).await.expect("board");
        let whole = started.elapsed();
        let assets = boards.shared.assets().expect("assets");
        let started = Instant::now();
        let canvas = match subject {
            Subject::Everything => overview::draw(&world, &assets, &boards.shared.ground),
            Subject::Around(at) => closeup::draw(&world, at, &assets, &boards.shared.ground),
        }
        .expect("canvas");
        let drawn = started.elapsed();
        jpeg(&canvas).expect("jpeg");
        println!(
            "{name}: {} bytes, first {whole:?}, drawing {drawn:?}, saving {:?}",
            bytes.len(),
            started.elapsed() - drawn
        );
        std::fs::write(out.join(format!("{name}.jpg")), bytes).expect("write");
    }
}
