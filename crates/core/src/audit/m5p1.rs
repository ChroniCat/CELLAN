use super::*;
use crate::model::Cell;

fn person(name: &str) -> (AuditAuthor, AuditKeyPair) {
    let keys = generate_keypair().unwrap();
    let author = AuditAuthor {
        display_name: name.into(),
        os_user: name.into(),
        machine: "TEST-PC".into(),
        pubkey_hex: keys.pubkey_hex.clone(),
    };
    (author, keys)
}

fn save(log: &mut AuditLog, before: &Workbook, after: &Workbook, who: &(AuditAuthor, AuditKeyPair), ts_ms: u64) {
    let delta = compute_net_diff(before, after, &who.0, &HashMap::new(), &[]);
    log.append_commit(after, who.0.clone(), &who.1, "保存修改", &delta, &[], None, ts_ms).unwrap();
}

/// 甲 writes A300 in #2, then 乙 fills A1:A`last` in #3.
fn filled_over_an_older_edit(last: u32) -> AuditLog {
    let (jia, yi) = (person("甲"), person("乙"));
    let base = Workbook::new_blank();
    let mut log = AuditLog::enable(&base, jia.0.clone(), &jia.1, 1_000).unwrap();
    let mut one = base.clone();
    one.sheets[0].set(299, 0, Cell { value: Value::Number(300.0), formula: None });
    save(&mut log, &base, &one, &jia, 2_000);
    let mut two = one.clone();
    for row in 0..last {
        two.sheets[0].set(row, 0, Cell { value: Value::Number(301.0), formula: None });
    }
    save(&mut log, &one, &two, &yi, 3_000);
    log
}

fn last_author(log: &AuditLog, row: u32) -> Option<(String, u64)> {
    log.lookup_blame("Sheet1", row, 0).map(|b| (b.author.display_name, b.seq))
}

#[test]
fn m5p1_448_a_gap_in_a_newer_commit_never_names_the_older_author() {
    let yi = || Some(("乙".to_string(), 3));
    let full = filled_over_an_older_edit(100_299);
    assert_eq!(last_author(&full, 299), yi(), "索引仍覆盖 A300");
    for last in [100_300, 100_500] {
        let log = filled_over_an_older_edit(last);
        let reread = AuditLog::decode_compact_bytes(&log.encode_compact_bytes().unwrap()).unwrap();
        for log in [&log, &reread] {
            assert_eq!(last_author(log, 99), yi(), "首段明细内的 A100");
            assert_eq!(last_author(log, 299), None, "填到 A{last} 时 A300 不得显示较早的甲");
            assert_eq!(last_author(log, 599), yi(), "末段索引内的 A600");
            let unknown = LastChange::Unconfirmed { seq: 3, ts_ms: 3_000, changes: last };
            assert_eq!(log.last_change("Sheet1", 299, 0), unknown, "说明是哪一版造成的缺口");
            assert_eq!(log.last_change("Sheet1", 299, 7), unknown, "索引装满后，没有记录的格子也不能断言没改过");
        }
    }
}

#[test]
fn m5p1_448_a_large_commit_that_the_index_still_covers_hides_nothing() {
    let (jia, yi) = (person("甲"), person("乙"));
    let base = Workbook::new_blank();
    let mut log = AuditLog::enable(&base, jia.0.clone(), &jia.1, 1_000).unwrap();
    let mut one = base.clone();
    one.sheets.push(Sheet::new("Other"));
    for row in 0..500 {
        one.sheets[0].set(row, 0, Cell { value: Value::Number(1.0), formula: None });
    }
    save(&mut log, &base, &one, &jia, 2_000);
    assert_eq!(last_author(&log, 499), Some(("甲".into(), 2)));
    assert_eq!(log.last_change("Sheet1", 499, 5), LastChange::NotFound, "没改过的空格");
    // Every cell of the large commit is written again: the index now starts at #3.
    let mut two = one.clone();
    for row in 0..500 {
        two.sheets[0].set(row, 0, Cell { value: Value::Number(2.0), formula: None });
    }
    save(&mut log, &one, &two, &yi, 3_000);
    assert_eq!(last_author(&log, 499), Some(("乙".into(), 3)));
    assert_eq!(log.last_change("Sheet1", 499, 5), LastChange::NotFound);
    assert_eq!(log.last_change("没有这张表", 0, 0), LastChange::NotFound);
}

const TERMS: usize = 170;

fn long_sum(terms: usize, step: usize) -> Cell {
    let refs = (1..=terms).map(|r| format!("$B${r}")).collect::<Vec<_>>().join(",");
    Cell { formula: Some(format!("=SUM({refs})+{step}").into()), value: Value::Empty }
}

fn filled(terms: usize, step: usize) -> Workbook {
    let mut wb = Workbook::new_blank();
    let formula = long_sum(terms, step);
    for row in 0..120 {
        wb.sheets[0].set(row, 0, formula.clone());
    }
    wb
}

/// A log with `saves` signed commits, each changing one constant in 120 formulas. The last one
/// goes through the ordinary save path.
fn formula_history(terms: usize, saves: usize, budget: Option<u32>) -> (AuditLog, Workbook) {
    let who = person("财务甲");
    let start = filled(terms, 0);
    let mut log = AuditLog::enable(&start, who.0.clone(), &who.1, 1_000).unwrap();
    log.max_embedded_bytes = budget.unwrap_or(log.max_embedded_bytes);
    let sheet_idx = log.resolve_sheet_slot_by_name("Sheet1").unwrap();
    for step in 1..saves {
        let snap = |step| AuditSnap::from_cell(Some(&long_sum(terms, step)));
        let (before, after) = (snap(step - 1), snap(step));
        let mut commit = AuditCommit {
            seq: log.commits.last().unwrap().seq + 1,
            ts_ms: 1_000 + step as u64,
            prev_hash: log.head_hash().to_string(),
            state_hash: String::new(),
            external_gap_hash: None,
            committer_idx: 0,
            action: "保存修改".into(),
            cells: (0..120)
                .map(|row| AuditCellChange {
                    sheet_idx, row, col: 0, before: before.clone(), after: after.clone(), author_idx: 0,
                })
                .collect(),
            total_cell_changes: 120,
            overflow_digest: String::new(),
            bulk_ops: Vec::new(),
            co_signers: Vec::new(),
            strict_alert: false,
            commit_hash: String::new(),
            sig_hex: String::new(),
        };
        let digest = commit.compute_hash(&log.doc_id);
        commit.commit_hash = hex_encode(&digest);
        commit.sig_hex = who.1.sign_digest(&digest).unwrap();
        log.commits.push(Arc::new(commit));
    }
    log.compact_cache.mark_mutated();
    let (before, after) = (filled(terms, saves - 1), filled(terms, saves));
    save(&mut log, &before, &after, &who, 9_000);
    (log, after)
}

/// Every commit is either embedded or in an archive of this session, in order and verifiable.
fn assert_complete(log: &AuditLog, wb: &Workbook, saves: usize) {
    let reread = AuditLog::decode_compact_bytes(&log.encode_compact_bytes().unwrap())
        .unwrap_or_else(|e| panic!("{saves} 笔保存后的审计记录读不回来：{e}"));
    assert_eq!(reread.commits, log.commits);
    let verdict = reread.verify_against_workbook(wb);
    assert_eq!(verdict.severity, AuditSeverity::Verified, "{:?}", verdict.issues);
    let mut seqs: Vec<u64> = Vec::new();
    for archive in &log.unarchived {
        assert!(reread.verify_cold_archive(archive).valid);
        seqs.extend(archive.commits.iter().map(|c| c.seq));
    }
    seqs.extend(reread.commits.iter().map(|c| c.seq));
    assert_eq!(seqs, (1..=saves as u64 + 1).collect::<Vec<_>>(), "折叠的提交全部进入归档");
}

#[test]
fn m5p1_401_long_formula_history_is_folded_before_it_becomes_unreadable() {
    let (log, wb) = formula_history(TERMS, 90, None);
    assert_complete(&log, &wb, 90);
    assert!(log.commits.len() >= 30, "只折叠超出部分，保留 {} 笔明细", log.commits.len());

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("formulas.xlsx");
    let mut wb = wb;
    log.bind_workbook_sheets(&mut wb);
    wb.audit.log = Some(Arc::new(log.clone()));
    crate::xlsx::save_atomic(&path, &wb).unwrap();
    let opened = crate::xlsx::load(&path).unwrap();
    assert_eq!(opened.audit.log.as_ref().expect("重开后仍有审计记录").commits, log.commits);
}

#[test]
fn m5p1_401_histories_within_the_limit_keep_every_commit() {
    let (short, wb) = formula_history(3, 90, None);
    assert_eq!((short.commits.len(), short.rollups.len()), (91, 0), "短公式不提前折叠");
    assert_complete(&short, &wb, 90);
    // A small storage budget is met by folding, and what is left still reads back.
    let (tiny, wb) = formula_history(TERMS, 6, Some(2500));
    assert!(tiny.commits.len() < 7);
    assert_complete(&tiny, &wb, 6);
}
