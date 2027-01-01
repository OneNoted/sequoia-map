use chrono::{DateTime, TimeDelta, Utc};
use sequoia_shared::{GuildRef, Region as Place, Territory, TerritoryMap, TerritoryRuntimeData};

use super::regions::{Mask, regions};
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
fn neighbouring_lands_of_one_guild_form_one_region() {
    let world = world();
    let mut sizes: Vec<usize> = regions(&world)
        .iter()
        .map(|region| region.lands.len())
        .collect();
    sizes.sort_unstable();
    assert_eq!(sizes, [1, 1, 1, 1, 2]);
}

#[test]
fn externals_stop_after_three_steps_and_skip_other_guilds() {
    let world = world();
    let mut names: Vec<&str> = closeup::externals(&world, 0)
        .into_iter()
        .map(|at| world.lands[at].name.as_str())
        .collect();
    names.sort_unstable();
    assert_eq!(names, ["B", "D", "E"]);
}

#[test]
fn a_dark_guild_colour_becomes_readable_and_a_light_one_stays() {
    let light =
        |[r, g, b]: [u8; 3]| 0.2126 * f32::from(r) + 0.7152 * f32::from(g) + 0.0722 * f32::from(b);
    assert!(light(readable([40, 24, 60])) >= 109.0);
    assert_eq!(readable([148, 254, 188]), [148, 254, 188]);
}

#[test]
fn the_gap_between_two_lands_of_one_guild_is_filled() {
    let world = world();
    let view = View {
        left: 0.0,
        top: -2000.0,
        scale: 1.0,
        x: 10.0,
        y: 10.0,
    };
    let mut canvas = Pixmap::new(400, 300).expect("canvas");
    Mask::new(&world, 400, 300, |_| view).paint(&mut canvas, &world, |_| regions::Paints {
        fill: 1.0,
        edge: 1.0,
        border: 1,
    });
    assert_eq!(canvas.pixel(112, 50).expect("gap").alpha(), 255);
    assert_eq!(canvas.pixel(300, 250).expect("empty").alpha(), 0);
}

#[test]
fn a_name_is_drawn_on_the_visible_part_of_a_large_region() {
    let world = World::new(
        &TerritoryMap::from([("A".to_string(), land("Sequoia", [-900, -2000], &[]))]),
        now(),
    );
    let view = View {
        left: -900.0,
        top: -2000.0,
        scale: 10.0,
        x: -940.0,
        y: 0.0,
    };
    let assets = Assets::load(std::path::Path::new(ASSETS)).expect("assets");
    let visible = Rect::from_xywh(0.0, 0.0, 200.0, 200.0).expect("visible");
    let mut canvas = Pixmap::new(200, 200).expect("canvas");
    let mut taken = Vec::new();
    let region = &regions(&world)[0];
    overview::name(
        &mut canvas,
        &world,
        &assets,
        region,
        &mut taken,
        |_| view,
        (visible, 2),
    );
    assert!(
        taken.len() == 1 && taken[0].right() <= 62.0 && taken[0].left() >= 0.0,
        "{taken:?}"
    );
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
