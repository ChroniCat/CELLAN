#![cfg(test)]
use super::*;

#[test]
fn m5p2c_798_deep_loaded_matches_and_real_empty_state() {
    let env = crate::test_env::TestEnv::new("qv-tree-filter");
    let ctx = egui::Context::default();
    let (tx, rx) = channel();
    let mut t = FileTree {
        roots: vec![],
        children: HashMap::new(),
        expanded: HashSet::new(),
        loading: HashSet::new(),
        requests: None,
        pending_location: None,
        roots_to_probe: vec![],
        probes: HashSet::new(),
        tx,
        rx,
        quick_rx: None,
        error: None,
        manual: String::new(),
        filter: String::new(),
        current: None,
        recent: vec![],
        quick: vec![],
        selected: None,
        started: true,
    };
    let draw = |t: &mut FileTree, root: &Path, filter: &str| {
        t.filter = filter.into();
        let mut flat = vec![];
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                flat.clear();
                t.node_ui(ui, root, true, 0, filter, &mut None, &mut None, &mut flat);
            });
        });
        flat.into_iter().map(|e| e.0).collect::<Vec<_>>()
    };

    for depth in [7, 8, 13] {
        let root = env.path(&format!("depth-{depth}"));
        let mut here = root.clone();
        let mut nodes = vec![root.clone()];
        for _ in 0..depth {
            here = here.join("dir");
            nodes.push(here.clone());
        }
        std::fs::create_dir_all(&here).unwrap();
        let book = here.join("report.xlsx");
        sheetcore::xlsx::save_atomic(&book, &sheetcore::Workbook::new_blank()).unwrap();
        for p in nodes {
            t.expanded.insert(p.clone());
            t.children.insert(p.clone(), read_dir_entries(&p).unwrap());
        }
        assert_eq!(draw(&mut t, &root, "").last(), Some(&book));
        assert_eq!(
            draw(&mut t, &root, "report.xlsx").last(),
            Some(&book),
            "depth={depth}"
        );
    }
    assert!(draw(&mut t, &env.path("depth-8"), "missing.xlsx").is_empty());
}
