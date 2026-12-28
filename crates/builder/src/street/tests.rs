use super::*;
use omp_core::street::{Geometry, class_of};

use crate::addr::osm::StreetWay;
use crate::admin::read::{AdminData, Area, ReadStats};
use crate::geom::project;
use crate::street::grid;

fn area(id: i64, level: u8, name: &str, sw: (f64, f64), ne: (f64, f64)) -> Area {
    let (sw, ne) = (project(sw.0, sw.1), project(ne.0, ne.1));
    Area {
        osm_id: id,
        level,
        name: name.into(),
        alt_names: Vec::new(),
        iso: (level == 4).then(|| "US-OH".into()),
        population: None,
        border_type: None,
        place: None,
        label: None,
        rings: vec![vec![
            [sw[0], ne[1]],
            [ne[0], ne[1]],
            [ne[0], sw[1]],
            [sw[0], sw[1]],
        ]],
        broken: false,
    }
}

fn admin() -> Admin {
    Admin::build(AdminData {
        areas: vec![
            area(1, 4, "Ohio", (38.5, -85.0), (42.0, -80.5)),
            area(2, 8, "Westville", (39.9, -83.2), (40.1, -83.0)),
            area(3, 8, "Eastville", (39.9, -83.0), (40.1, -82.8)),
        ],
        places: Vec::new(),
        stats: ReadStats::default(),
    })
}

fn way(id: i64, name: &str, nodes: &[(i64, f64, f64)]) -> StreetWay {
    StreetWay {
        id,
        names: vec![name.into()],
        nnames: 1,
        class: class_of("residential").unwrap(),
        refs: nodes.iter().map(|n| n.0).collect(),
        coords: nodes.iter().map(|n| project(n.1, n.2)).collect(),
    }
}

/// Main Street runs east from Westville into Eastville (way 0, cut at the boundary) and
/// on as "Main St" (way 1); County Road 5 is a 60 km rural way (way 2); Elm St is a T of
/// two ways (3, 4); Oak Avenue crosses Main Street without joining it (way 5).
fn ways() -> Vec<StreetWay> {
    let main: Vec<(i64, f64, f64)> = (0..=20)
        .map(|i| (1 + i, 40.0, -83.155 + 0.01 * i as f64))
        .collect();
    let main2: Vec<(i64, f64, f64)> = (0..=5)
        .map(|i| (21 + i, 40.0, -82.955 + 0.01 * i as f64))
        .collect();
    let county: Vec<(i64, f64, f64)> = (0..=70)
        .map(|i| (1000 + i, 39.0, -84.5 + 0.01 * i as f64))
        .collect();
    let elm: Vec<(i64, f64, f64)> = (0..=4)
        .map(|i| (100 + i, 40.005, -83.06 + 0.01 * i as f64))
        .collect();
    let spur = [
        (102, 40.005, -83.04),
        (110, 40.015, -83.04),
        (111, 40.025, -83.04),
    ];
    let oak = [
        (200, 39.99, -83.105),
        (5, 40.0, -83.115),
        (201, 40.01, -83.125),
    ];
    vec![
        way(10, "Main Street", &main),
        way(11, "Main St", &main2),
        way(12, "County Road 5", &county),
        way(13, "Elm St", &elm),
        way(14, "Elm Street", &spur),
        way(15, "Oak Avenue", &oak),
    ]
}

fn table(ways: &[StreetWay], admin: &Admin) -> Table {
    Table::build(ways.iter().cloned().collect(), admin, None).unwrap()
}

fn streets(t: &Table) -> impl Iterator<Item = Street<'_>> {
    (0..t.len()).map(|i| t.street(i))
}

fn named<'a>(t: &'a Table, key: &str) -> Vec<Street<'a>> {
    streets(t)
        .filter(|s| street_key(s.name()) == street_key(key))
        .collect()
}

/// The street as the app holds it, with the offset of every point.
fn geometry(s: Street) -> Geometry {
    Geometry::new(s.parts().map(<[P]>::to_vec).collect())
}

#[test]
fn ways_come_back_from_the_flat_arrays() {
    let mut list = ways();
    // A way with only refs, and one sharing names with others.
    list[2].names = vec!["CR 5".into(), "SR 1".into()];
    list[2].nnames = 0;
    list[3].names.push("Main Street".into());
    let flat: Ways = list.iter().cloned().collect();
    assert_eq!(flat.len(), list.len());
    assert_eq!(
        flat.points(),
        list.iter().map(|w| w.coords.len()).sum::<usize>()
    );
    for (i, w) in list.iter().enumerate() {
        let g = flat.get(i);
        assert_eq!(
            (g.id, &g.names, g.nnames, g.class),
            (w.id, &w.names, w.nnames, w.class)
        );
        assert_eq!((&g.refs, &g.coords), (&w.refs, &w.coords));
    }
    let names = flat.names();
    let shared = |&n: &u32| names.get(n) == "Main Street";
    assert_eq!((0..names.len() as u32).filter(shared).count(), 1);
    let mut flat = flat;
    flat.drop_refs();
    assert!(flat.at(1).refs.is_empty());
    assert_eq!(flat.at(1).coords, list[1].coords);
}

#[test]
fn ends_are_found_by_node_and_key() {
    // IDs far enough apart that a bucket holds several nodes.
    let big = 13_500_000_000;
    let ends = vec![(7, 1, 4), (big, 2, 9), (7, 1, 3), (7, 2, 5), (8, 1, 6)];
    let index = EndIndex::new([ends.clone(), ends].concat());
    assert!(index.shift > 0);
    let at = |node, key| index.at(node, key).collect::<Vec<_>>();
    assert_eq!(at(7, 1), [3, 4]);
    assert_eq!(at(7, 2), [5]);
    assert_eq!(at(8, 1), [6]);
    assert_eq!(at(big, 2), [9]);
    assert!(at(9, 1).is_empty() && at(big, 1).is_empty() && at(big * 2, 2).is_empty());
    assert!(EndIndex::new(Vec::new()).at(7, 1).next().is_none());
}

#[test]
fn streets_split_by_town_and_length() {
    let (admin, ways) = (admin(), ways());
    let t = table(&ways, &admin);
    // Main Street: the Westville piece, and the Eastville piece with Main St.
    let main = named(&t, "Main Street");
    assert_eq!(main.len(), 2);
    let mut towns: Vec<&str> = main.iter().map(|s| s.town()).collect();
    towns.sort_unstable();
    assert_eq!(towns, ["Eastville", "Westville"]);
    assert!(main.iter().all(|s| s.town_source() == Source::Admin));
    assert_eq!(t.stats.cuts_area, 1);

    // County Road 5: 60 km in pieces of 5 km, in streets of 20–25 km.
    let county = named(&t, "County Road 5");
    assert_eq!(county.len(), 3);
    for s in &county {
        let len = s.length_m();
        assert!((15_000.0..=25_500.0).contains(&len), "{len}");
        assert_eq!(s.parts().len(), 1);
    }
    assert!(t.stats.cuts_length >= 11);

    // Elm St: one street of two parts, the spur its own part.
    let elm = named(&t, "Elm St");
    assert_eq!(elm.len(), 1);
    let g = geometry(elm[0]);
    assert_eq!(g.parts.len(), 2);
    assert_eq!(named(&t, "Oak Avenue").len(), 1);
    // Straight lines keep only their ends.
    assert_eq!(g.parts[0].len(), 2);
    // The spur starts on a fresh 5 m step, so rounded offsets near either end of the gap
    // stay on their own part.
    let end0 = *g.cum[0].last().unwrap();
    let start1 = g.cum[1][0];
    assert_eq!(start1 % STEP_M, 0.0);
    assert!(start1 >= (end0 / STEP_M).ceil() * STEP_M + STEP_M);
    let round = |m: f64| (m / STEP_M).round() * STEP_M;
    let at = |m: f64| elm[0].point_at(m);
    let near_end = dist(at(round(end0 - 0.1)), at(end0)) * g.mpu;
    assert!(near_end <= STEP_M / 2.0 + 0.1, "{near_end}");
    assert_eq!(at(round(start1 + 0.1)), g.parts[1][0]);
}

#[test]
fn postal_town_joins_across_the_boundary() {
    let (admin, ways) = (admin(), ways());
    let cities = ["SPRINGFIELD", ""].into_iter().collect();
    let votes = [
        (0, ways[0].coords[3], 0),
        (0, ways[0].coords[18], 0),
        (1, ways[1].coords[2], 0),
        (1, ways[1].coords[3], 1),
    ];
    let dir = tempfile::tempdir().unwrap();
    let votes = Spill::write(&dir.path().join("votes"), votes.to_vec()).unwrap();
    let flat = ways.iter().cloned().collect();
    let t = Table::build(flat, &admin, Some((&votes, &cities))).unwrap();
    let main = named(&t, "Main Street");
    assert_eq!(main.len(), 1);
    assert_eq!(main[0].town(), "Springfield");
    assert_eq!(main[0].town_source(), Source::Addresses);
    // Elm St has no addresses; its neighbours in Westville give Springfield.
    let elm = named(&t, "Elm St");
    assert_eq!(elm[0].town(), "Springfield");
    assert_eq!(elm[0].town_source(), Source::Neighbours);
    assert_eq!(t.stats.by_postal_town, 1);
}

#[test]
fn every_way_point_locates_on_its_street() {
    let (admin, ways) = (admin(), ways());
    let t = table(&ways, &admin);
    for (w, way) in ways.iter().enumerate() {
        for s in way.coords.windows(2) {
            let mid = [
                ((u64::from(s[0][0]) + u64::from(s[1][0])) / 2) as u32,
                ((u64::from(s[0][1]) + u64::from(s[1][1])) / 2) as u32,
            ];
            // Just north of the way is its left when walking east.
            let north = [mid[0], mid[1] - 200];
            let spot = t.locate(w as u32, north).unwrap();
            let st = t.street(spot.street as usize);
            let a = st.point_at(spot.offset_m - 1.0);
            let b = st.point_at(spot.offset_m + 1.0);
            if s[1][0] > s[0][0] + 1000 {
                assert_eq!(spot.left, b[0] > a[0], "way {w}");
            }
            for p in [s[0], mid] {
                let spot = t.locate(w as u32, p).unwrap();
                let st = t.street(spot.street as usize);
                assert_eq!(street_key(st.name()), street_key(&way.names[0]));
                let g = geometry(st);
                let d = dist(p, st.point_at(spot.offset_m)) * g.mpu;
                assert!(d < 1.0, "way {w}: {d} m");
                // Projected onto the whole street, as the app does, it is the same place.
                let (whole, app) = (t.project_onto(spot.street, p), g.project(p));
                assert_eq!(whole.offset_m, app.offset_m);
                assert_eq!(whole.left, app.left);
            }
        }
    }
    // Every piece is in exactly one street.
    let streets = t.piece_streets();
    assert_eq!(streets.len() as u64, t.stats.pieces);
    assert!(streets.iter().all(|&s| (s as usize) < t.len()));
}

#[test]
fn sections_round_trip() {
    let (admin, ways) = (admin(), ways());
    let t = table(&ways, &admin);
    // Small blocks, so the cursor restarts.
    let (sstr, sgeo, sizes) = encode::sections(&t, 16).unwrap();
    assert_eq!(sizes.streets, t.len() as u64);
    assert!(sizes.sgeo_blocks > 1);
    let decoded = encode::decode(&sstr, &sgeo).unwrap();
    assert_eq!(decoded.len(), t.len());
    for (s, (r, parts)) in streets(&t).zip(&decoded) {
        assert_eq!(r.name, s.name());
        assert_eq!(r.town, s.town());
        assert_eq!(r.class, s.class());
        assert_eq!(r.admin, s.admin());
        assert_eq!(r.length_m, s.length_m().round() as u64);
        assert_eq!(*parts, geometry(s).parts);
    }

    // The app's reader decodes the same streets, offsets and grid.
    let mut loose = vec![t.street(0).parts().next().unwrap()[0]];
    loose.push(project(45.0, -75.0));
    let (sgrd, gsizes) = grid::section(&t, &loose, omp_core::grid::ZOOM, 64).unwrap();
    assert!(gsizes.blocks > 1 && gsizes.loose_cells == 2);
    let dir = tempfile::tempdir().unwrap();
    let pack = crate::build::test_pack(
        dir.path(),
        &[
            (encode::SSTR, &sstr),
            (encode::SGEO, &sgeo),
            (grid::SGRD, &sgrd),
        ],
    );
    let core = omp_core::street::Streets::open(pack.clone())
        .unwrap()
        .unwrap();
    let cells = omp_core::grid::Grid::open(pack).unwrap().unwrap();
    assert_eq!(cells.count() as u64, gsizes.cells);
    assert_eq!(core.count() as usize, t.len());
    for (i, s) in streets(&t).enumerate() {
        let r = core.street(i as u32).unwrap();
        assert_eq!(
            (&r.name[..], &r.town[..], r.class, r.admin),
            (s.name(), s.town(), s.class(), s.admin())
        );
        assert!(s.alt_names().eq(r.alt_names.iter()) && s.refs().eq(r.refs.iter()));
        let g = core.geometry(i as u32).unwrap();
        assert!(s.parts().eq(g.parts.iter()));
        // The app measures offsets the same way.
        let len = g.length_m();
        assert_eq!(s.length_m(), len);
        for m in [-1.0, 0.0, 7.5, len / 2.0, len, len + 1.0] {
            assert_eq!(s.point_at(m), g.point_at(m));
        }
        for part in s.parts() {
            for p in part {
                let (x, y) = omp_core::grid::cell_xy(*p);
                assert!(cells.cell(x, y).unwrap().streets.contains(&(i as u32)));
            }
        }
    }
    let (x, y) = omp_core::grid::cell_xy(loose[1]);
    assert!(cells.cell(x, y).unwrap().loose);
}
