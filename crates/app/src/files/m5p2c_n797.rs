#![cfg(test)]
use super::*;

#[test]
fn m5p2c_797_hidden_extensions_do_not_consume_the_openable_tree_quota() {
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

    let root = env.path("wide");
    std::fs::create_dir_all(&root).unwrap();
    let book = root.join("Z-report.xlsx");
    sheetcore::xlsx::save_atomic(&book, &sheetcore::Workbook::new_blank()).unwrap();
    t.expanded.insert(root.clone());
    for i in 1..=601 {
        std::fs::write(root.join(format!("A-report-{i}.txt")), b"").unwrap();
        if i >= 599 {
            t.children
                .insert(root.clone(), read_dir_entries(&root).unwrap());
            for query in ["", "report", "z-report"] {
                assert_eq!(
                    draw(&mut t, &root, query),
                    vec![root.clone(), book.clone()],
                    "txt={i} query={query}"
                );
            }
        }
    }
    for i in 1..=600 {
        std::fs::write(root.join(format!("A-{i}.xlsx")), b"").unwrap();
    }
    t.children
        .insert(root.clone(), read_dir_entries(&root).unwrap());
    assert_eq!(draw(&mut t, &root, "").len(), MAX_ROWS + 1);
    assert_eq!(draw(&mut t, &root, "z-report"), vec![root.clone(), book]);
}
