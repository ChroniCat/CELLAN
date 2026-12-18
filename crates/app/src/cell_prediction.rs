//! Same-column suggestions live only for the active grid edit.
mod candidates;
#[cfg(test)]
mod commit_tests;
pub(crate) mod popup;
#[cfg(test)]
mod tests;

use crate::EditState;
use sheetcore::{
    Value,
    model::{DateSystem, Sheet},
    store::CellVersion,
};

#[derive(Clone, PartialEq)]
struct Source {
    sheet: u64,
    cell: (u32, u32),
    version: CellVersion,
    visibility: [u64; 5],
}

impl Source {
    fn new(sheet: &Sheet, cell: (u32, u32)) -> Self {
        Self {
            sheet: sheet.identity,
            cell,
            version: sheet.cell_version().clone(),
            visibility: [
                sheet.rows.zero_size_revision(),
                sheet.cols.zero_size_revision(),
                sheet.hidden_rows.revision(),
                sheet.hidden_rows_user.revision(),
                sheet.hidden_cols.revision(),
            ],
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct Prediction {
    query: String,
    source: Option<Source>,
    pub(crate) items: Vec<String>,
    pub(crate) selected: Option<usize>,
    dismissed: bool,
}

impl Prediction {
    pub(crate) fn active(&self) -> bool {
        self.source.is_some()
    }
}

fn unique_suffix<'a>(items: &'a [String], query: &str) -> Option<&'a str> {
    let [text] = items else { return None };
    let mut prefix = query.chars().flat_map(char::to_lowercase);
    for (at, c) in text.char_indices() {
        for ch in c.to_lowercase() {
            if prefix.next() != Some(ch) {
                return None;
            }
        }
        if prefix.clone().next().is_none() {
            let suffix = &text[at + c.len_utf8()..];
            return (!suffix.is_empty()).then_some(suffix);
        }
    }
    None
}

impl EditState {
    pub(crate) fn refresh_prediction(&mut self, sheet: &Sheet, target: (u32, u32)) {
        if self.buf.len() > candidates::MAX_QUERY_BYTES {
            self.clear_prediction();
            return;
        }
        let source = Source::new(sheet, target);
        let same_query = self.prediction.query == self.buf;
        if same_query
            && (self.prediction.dismissed || self.prediction.source.as_ref() == Some(&source))
        {
            return;
        }
        let items = candidates::suggest(sheet, target, &self.buf);
        self.autocomplete_suffix = unique_suffix(&items, &self.buf).map(str::to_owned);
        self.prediction = Prediction {
            query: self.buf.clone(),
            source: Some(source),
            items,
            ..Default::default()
        };
    }

    pub(crate) fn dismiss_prediction(&mut self) {
        self.clear_prediction();
        self.prediction.query.clone_from(&self.buf);
        self.prediction.dismissed = true;
    }

    pub(crate) fn clear_prediction(&mut self) {
        self.prediction = Prediction::default();
        self.autocomplete_suffix = None;
    }

    pub(crate) fn accept_prediction(&mut self, idx: usize) {
        if let Some(value) = self.prediction.items.get(idx) {
            self.buf.clone_from(value);
            self.caret = self.buf.chars().count();
            self.caret_override = Some(self.caret);
            self.text_selection = None;
            self.clear_prediction();
            self.prediction_literal = Some(self.buf.clone());
        }
    }

    // Use the editor's existing quote-prefix path for identifiers, dates and
    // formula-like text. Validation, undo, XLSX and peers see the same input.
    pub(crate) fn preserve_prediction_text(
        &mut self,
        format: &str,
        date_system: DateSystem,
    ) -> bool {
        let Some(literal) = self.prediction_literal.as_deref() else {
            return false;
        };
        if self.buf != literal {
            return self.buf.strip_prefix('\'') == Some(literal);
        }
        if format.trim() == "@" {
            return true;
        }
        let parsed = sheetcore::input_parse::parse_cell_input(&self.buf, format, date_system);
        if !matches!(parsed.value, Value::Text(ref val) if val.as_ref() == self.buf)
            || sheetcore::input_parse::normalize_formula_input(&self.buf).is_some()
        {
            self.buf.insert(0, '\'');
            self.caret += 1;
            self.caret_override = Some(self.caret);
        }
        true
    }
}

#[cfg(test)]
impl crate::SheetApp {
    pub(crate) fn autocomplete_column_match(
        &self,
        r: u32,
        c: u32,
        query: &str,
    ) -> Option<(String, String)> {
        let mut ed = EditState::new(query.into());
        if self.app.prefs.autocomplete {
            ed.refresh_prediction(self.wb.sheet(self.sheet_idx), (r, c));
        }
        ed.prediction
            .items
            .into_iter()
            .next()
            .zip(ed.autocomplete_suffix)
    }
}
