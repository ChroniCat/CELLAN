use super::*;
use sheetcore::model::{CellRef, Sheet};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct CommentOp {
    pub(super) action: String,
    pub(super) row: u32,
    pub(super) col: u32,
    pub(super) text: Option<String>,
    pub(super) author: Option<String>,
    pub(super) threaded: bool,
    pub(super) reply_index: Option<usize>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct CommentPinPlan {
    pub(super) pin: Vec<CellRef>,
    pub(super) unpin: Vec<CellRef>,
}

impl CommentPinPlan {
    pub(super) fn is_empty(&self) -> bool {
        self.pin.is_empty() && self.unpin.is_empty()
    }
}

pub(super) fn parse(
    sheet: &Sheet,
    ops: &[JsonValue],
) -> Result<Vec<CommentOp>, (String, JsonValue)> {
    let mut parsed_ops = Vec::with_capacity(ops.len());
    for (idx, op) in ops.iter().enumerate() {
        let Some(action) = op.get("action").and_then(JsonValue::as_str) else {
            return Err((
                format!("管理批注失败：第 {} 项缺少 action", idx + 1),
                json!({"ok": false, "error": format!("第 {} 项缺少 action", idx + 1)}),
            ));
        };
        let Some(addr) = op.get("cell").and_then(JsonValue::as_str) else {
            return Err((
                format!("管理批注失败：第 {} 项缺少 cell", idx + 1),
                json!({"ok": false, "error": format!("第 {} 项缺少 cell", idx + 1)}),
            ));
        };
        let Some((r, c)) = checked_address(addr) else {
            return Err((
                format!("管理批注失败：无效单元格地址 {addr}"),
                json!({"ok": false, "error": format!("无效单元格地址: {addr}")}),
            ));
        };
        let reply_index = match op.get("reply_index") {
            None | Some(JsonValue::Null) => None,
            Some(v) => match v.as_u64().and_then(|n| usize::try_from(n).ok()) {
                Some(n) => Some(n),
                None => {
                    return Err((
                        format!("管理批注失败：第 {} 项 reply_index 必须为非负整数", idx + 1),
                        json!({"ok": false, "error": format!("第 {} 项 reply_index 必须为非负整数", idx + 1)}),
                    ));
                }
            },
        };
        let (nr, nc) = sheet
            .merge_at(r, c)
            .map(|(mr1, mc1, _, _)| (mr1, mc1))
            .unwrap_or((r, c));
        parsed_ops.push(CommentOp {
            action: action.to_string(),
            row: nr,
            col: nc,
            text: op
                .get("text")
                .and_then(JsonValue::as_str)
                .map(str::to_string),
            author: op
                .get("author")
                .and_then(JsonValue::as_str)
                .map(str::to_string),
            threaded: op
                .get("threaded")
                .and_then(JsonValue::as_bool)
                .unwrap_or(false),
            reply_index,
        });
    }
    Ok(parsed_ops)
}

pub(super) fn coords(ops: &[CommentOp]) -> Vec<(u32, u32)> {
    ops.iter().map(|op| (op.row, op.col)).collect()
}

pub(super) fn touches_threads(sheet: &Sheet, ops: &[CommentOp]) -> bool {
    ops.iter().any(|op| {
        let key = CellRef::new(op.row, op.col);
        match op.action.as_str() {
            "set" => op.threaded || sheet.threads.contains_key(&key),
            "delete" => sheet.threads.contains_key(&key),
            "reply" | "resolve" | "reopen" | "edit_reply" | "delete_reply" => true,
            _ => false,
        }
    })
}

/// Where each reply of a thread is now. `reply_index` counts the thread as the
/// caller read it, so deleting one reply must not renumber the next operation.
#[derive(Default)]
struct ReplySlots(std::collections::BTreeMap<CellRef, Vec<Option<usize>>>);

impl ReplySlots {
    /// Follow the thread before an operation reads or changes it.
    fn track(&mut self, sh: &Sheet, key: CellRef) {
        let live = sh.threads.get(&key).map_or(0, |t| t.entries.len());
        let slots = self.0.entry(key).or_default();
        let known = slots.iter().flatten().count();
        slots.extend((known..live).map(Some));
    }

    fn position(&self, key: CellRef, index: usize) -> Result<usize, String> {
        match self.0.get(&key).and_then(|slots| slots.get(index)) {
            Some(Some(at)) => Ok(*at),
            Some(None) => Err(format!("reply_index {index} 已在本批操作中删除")),
            None => Err(format!(
                "reply_index {index} 超出范围（共 {} 条）",
                self.0.get(&key).map_or(0, Vec::len)
            )),
        }
    }

    fn removed(&mut self, key: CellRef, at: usize) {
        for slot in self.0.get_mut(&key).into_iter().flatten() {
            *slot = match *slot {
                Some(i) if i == at => None,
                Some(i) if i > at => Some(i - 1),
                other => other,
            };
        }
    }

    fn forget(&mut self, key: CellRef) {
        self.0.remove(&key);
    }
}

/// Text written by someone else that these operations would replace.
pub(super) fn rewrites_other_author(sheet: &Sheet, ops: &[CommentOp], me: &str) -> bool {
    let other = |author: &str| !author.trim().is_empty() && author.trim() != me.trim();
    ops.iter().any(|op| {
        let key = CellRef::new(op.row, op.col);
        let thread = sheet.threads.get(&key);
        match op.action.as_str() {
            "set" => match thread {
                Some(t) => t.entries.first().is_some_and(|e| other(&e.author)),
                None => sheet.notes.get(&key).is_some_and(|n| other(&n.author)),
            },
            "edit_reply" => op.reply_index
                .and_then(|i| thread?.entries.get(i))
                .is_some_and(|e| other(&e.author)),
            _ => false,
        }
    })
}

pub(super) fn apply(
    sh: &mut Sheet,
    parsed_ops: Vec<CommentOp>,
    default_author: &str,
    ts: &str,
) -> (usize, usize, Vec<String>, Vec<CellRef>, CommentPinPlan) {
    let mut removed = Vec::new();
    let mut desired_pins = std::collections::BTreeMap::<CellRef, bool>::new();
    let mut applied = 0usize;
    let mut skipped = 0usize;
    let mut errors: Vec<String> = Vec::new();
    let mut slots = ReplySlots::default();

    {
        for CommentOp {
            action,
            row: r,
            col: c,
            text: text_opt,
            author: author_opt,
            threaded,
            reply_index,
        } in parsed_ops
        {
            let key = sheetcore::model::CellRef::new(r, c);
            slots.track(sh, key);
            let author = author_opt
                .as_deref()
                .map(str::trim)
                .filter(|a| !a.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| default_author.to_owned());
            match action.as_str() {
                "set" => {
                    let txt = text_opt
                        .unwrap_or_default()
                        .trim_end_matches(&['\r', '\n'][..])
                        .to_string();
                    if txt.trim().is_empty() {
                        errors.push(format!("{}: set 操作缺少非空 text", cell_name(r, c)));
                        skipped += 1;
                        continue;
                    }
                    if let Some(tc) = sh.threads.get_mut(&key) {
                        if let Some(first) = tc.entries.first_mut() {
                            first.text = txt.clone();
                        } else {
                            tc.entries.push(sheetcore::notes::ThreadEntry {
                                id: sheetcore::notes::new_ooxml_guid(),
                                author: author.clone(),
                                timestamp: ts.to_owned(),
                                text: txt.clone(),
                            });
                        }
                        let n = sheetcore::notes::Note {
                            r,
                            c,
                            text: tc.summary_text(),
                            author: tc.root_author().to_string(),
                        };
                        sh.notes.insert(key, n);
                    } else if threaded {
                        let tc = sheetcore::notes::ThreadedComment {
                            r,
                            c,
                            resolved: false,
                            entries: vec![sheetcore::notes::ThreadEntry {
                                id: sheetcore::notes::new_ooxml_guid(),
                                author: author.clone(),
                                timestamp: ts.to_owned(),
                                text: txt.clone(),
                            }],
                        };
                        let n = sheetcore::notes::Note {
                            r,
                            c,
                            text: tc.summary_text(),
                            author: author.clone(),
                        };
                        sh.threads.insert(key, tc);
                        sh.notes.insert(key, n);
                    } else {
                        sh.notes.insert(
                            key,
                            sheetcore::notes::Note {
                                r,
                                c,
                                text: txt,
                                author,
                            },
                        );
                    }
                    applied += 1;
                }
                "reply" => {
                    let reply_txt = text_opt.unwrap_or_default().trim().to_string();
                    if reply_txt.is_empty() {
                        errors.push(format!("{}: reply 操作缺少非空 text", cell_name(r, c)));
                        skipped += 1;
                        continue;
                    }
                    let existing_note = sh.notes.get(&key).cloned();
                    let tc = sh.threads.entry(key).or_insert_with(|| {
                        let mut entries = Vec::new();
                        if let Some(ref on) = existing_note
                            && !on.text.trim().is_empty()
                        {
                            entries.push(sheetcore::notes::ThreadEntry {
                                id: sheetcore::notes::new_ooxml_guid(),
                                author: if on.author.trim().is_empty() {
                                    author.clone()
                                } else {
                                    on.author.trim().to_string()
                                },
                                timestamp: ts.to_owned(),
                                text: on.text.clone(),
                            });
                        }
                        sheetcore::notes::ThreadedComment {
                            r,
                            c,
                            resolved: false,
                            entries,
                        }
                    });
                    tc.entries.push(sheetcore::notes::ThreadEntry {
                        id: sheetcore::notes::new_ooxml_guid(),
                        author,
                        timestamp: ts.to_owned(),
                        text: reply_txt,
                    });
                    let n = sheetcore::notes::Note {
                        r,
                        c,
                        text: tc.summary_text(),
                        author: tc.root_author().to_string(),
                    };
                    sh.notes.insert(key, n);
                    applied += 1;
                }
                "resolve" | "reopen" => {
                    let want_resolved = action == "resolve";
                    let existing_note = sh.notes.get(&key).cloned();
                    if !sh.threads.contains_key(&key) && existing_note.is_none() {
                        skipped += 1;
                        continue;
                    }
                    let tc = sh.threads.entry(key).or_insert_with(|| {
                        let on = existing_note.as_ref().unwrap();
                        sheetcore::notes::ThreadedComment {
                            r,
                            c,
                            resolved: want_resolved,
                            entries: vec![sheetcore::notes::ThreadEntry {
                                id: sheetcore::notes::new_ooxml_guid(),
                                author: if on.author.trim().is_empty() {
                                    author.clone()
                                } else {
                                    on.author.trim().to_string()
                                },
                                timestamp: ts.to_owned(),
                                text: on.text.clone(),
                            }],
                        }
                    });
                    tc.resolved = want_resolved;
                    let n = sheetcore::notes::Note {
                        r,
                        c,
                        text: tc.summary_text(),
                        author: tc.root_author().to_string(),
                    };
                    sh.notes.insert(key, n);
                    applied += 1;
                }
                "edit_reply" => {
                    let Some(ridx) = reply_index else {
                        errors.push(format!("{}: edit_reply 操作缺少 reply_index", cell_name(r, c)));
                        skipped += 1;
                        continue;
                    };
                    let new_txt = text_opt
                        .unwrap_or_default()
                        .trim_end_matches(&['\r', '\n'][..])
                        .to_string();
                    if new_txt.trim().is_empty() {
                        errors.push(format!("{}: edit_reply 操作缺少非空 text", cell_name(r, c)));
                        skipped += 1;
                        continue;
                    }
                    let Some(tc) = sh.threads.get_mut(&key) else {
                        errors.push(format!("{}: 单元格不存在线程批注，无法编辑回复", cell_name(r, c)));
                        skipped += 1;
                        continue;
                    };
                    let at = match slots.position(key, ridx) {
                        Ok(at) => at,
                        Err(error) => {
                            errors.push(format!("{}: {error}", cell_name(r, c)));
                            skipped += 1;
                            continue;
                        }
                    };
                    tc.entries[at].text = new_txt;
                    let n = sheetcore::notes::Note {
                        r,
                        c,
                        text: tc.summary_text(),
                        author: tc.root_author().to_string(),
                    };
                    sh.notes.insert(key, n);
                    applied += 1;
                }
                "delete_reply" => {
                    let Some(ridx) = reply_index else {
                        errors.push(format!("{}: delete_reply 操作缺少 reply_index", cell_name(r, c)));
                        skipped += 1;
                        continue;
                    };
                    let mut remove_whole = false;
                    let mut updated_note = None;
                    let mut failed = false;
                    if let Some(tc) = sh.threads.get_mut(&key) {
                        match slots.position(key, ridx) {
                            Err(error) => {
                                errors.push(format!("{}: {error}", cell_name(r, c)));
                                skipped += 1;
                                failed = true;
                            }
                            Ok(at) => {
                                tc.entries.remove(at);
                                slots.removed(key, at);
                                if tc.entries.is_empty() {
                                    remove_whole = true;
                                } else {
                                    updated_note = Some(sheetcore::notes::Note {
                                        r,
                                        c,
                                        text: tc.summary_text(),
                                        author: tc.root_author().to_string(),
                                    });
                                }
                            }
                        }
                    } else {
                        errors.push(format!("{}: 单元格不存在线程批注，无法删除回复", cell_name(r, c)));
                        skipped += 1;
                        failed = true;
                    }
                    if failed {
                        continue;
                    }
                    if remove_whole {
                        sh.threads.remove(&key);
                        sh.notes.remove(&key);
                        slots.forget(key);
                        removed.push(key);
                        desired_pins.insert(key, false);
                    } else if let Some(n) = updated_note {
                        sh.notes.insert(key, n);
                    }
                    applied += 1;
                }
                "pin" => {
                    if sh.notes.contains_key(&key) || sh.threads.contains_key(&key) {
                        desired_pins.insert(key, true);
                        applied += 1;
                    } else {
                        errors.push(format!("{}: 单元格没有可固定的批注", cell_name(r, c)));
                        skipped += 1;
                    }
                }
                "unpin" => {
                    desired_pins.insert(key, false);
                    if sh.notes.contains_key(&key) || sh.threads.contains_key(&key) {
                        applied += 1;
                    } else {
                        skipped += 1;
                    }
                }
                "delete" => {
                    let rm_n = sh.notes.remove(&key).is_some();
                    let rm_t = sh.threads.remove(&key).is_some();
                    if rm_n || rm_t {
                        slots.forget(key);
                        removed.push(key);
                        desired_pins.insert(key, false);
                        applied += 1;
                    } else {
                        skipped += 1;
                    }
                }
                other => {
                    errors.push(format!("{}: 不支持的 action '{other}'", cell_name(r, c)));
                    skipped += 1;
                }
            }
        }
    }

    let mut pin_plan = CommentPinPlan::default();
    for (key, want_pin) in desired_pins {
        if want_pin {
            if sh.notes.contains_key(&key) || sh.threads.contains_key(&key) {
                pin_plan.pin.push(key);
            }
        } else {
            pin_plan.unpin.push(key);
        }
    }

    (applied, skipped, errors, removed, pin_plan)
}

pub(super) fn preview(app: &SheetApp, idx: usize, args: &JsonValue) -> Option<AiPendingPreview> {
    let src = app.wb.sheet(idx);
    let ops = parse(src, args["ops"].as_array()?).ok()?;
    let coords: BTreeSet<_> = ops.iter().map(|op| (op.row, op.col)).collect();
    let mut snapshot = Sheet::new(&src.name);
    for &(r, c) in &coords {
        let k = CellRef::new(r, c);
        if let Some(note) = src.notes.get(&k) {
            snapshot.notes.insert(k, note.clone());
        }
        if let Some(thread) = src.threads.get(&k) {
            snapshot.threads.insert(k, thread.clone());
        }
    }
    let (_, _, _, _, pin_plan) =
        apply(&mut snapshot, ops, &app.comment_author_default(), "");
    let pin_set: BTreeSet<CellRef> = pin_plan.pin.iter().copied().collect();
    let unpin_set: BTreeSet<CellRef> = pin_plan.unpin.iter().copied().collect();
    let display = |sh: &Sheet, key: CellRef| {
        if let Some(t) = sh.threads.get(&key) {
            format!(
                "{} [{}]",
                t.summary_text(),
                if t.resolved { "已解决" } else { "开放" }
            )
        } else if let Some(n) = sh.notes.get(&key) {
            format!("{}: {}", n.author, n.text)
        } else {
            String::new()
        }
    };
    let mut cells = Vec::new();
    let mut rects = Vec::new();
    for (r, c) in coords {
        let k = CellRef::new(r, c);
        let before = display(src, k);
        let mut after = display(&snapshot, k);
        if pin_set.contains(&k) {
            after = if after.is_empty() {
                "[固定批注]".to_owned()
            } else {
                format!("{after} [固定批注]")
            };
        } else if unpin_set.contains(&k) && after == before && !before.is_empty() {
            after = format!("{after} [取消固定]");
        }
        if before != after {
            rects.push((r, c, r, c));
            cells.push((r, c, before, after));
        }
    }
    Some(AiPendingPreview {
        sheet_idx: idx,
        rects,
        cells,
    })
}
