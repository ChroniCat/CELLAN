//! System file and message dialogs. They keep the UI thread until the user answers, so every one is
//! opened from here, where the slow-frame log learns how long that took.

use crate::slow_frame::Wait;
use std::path::{Path, PathBuf};

pub(crate) use rfd::{MessageButtons, MessageDialogResult};

/// `rfd::FileDialog` with the waiting time recorded.
#[derive(Clone, Default)]
pub(crate) struct FileDialog(rfd::FileDialog);

impl FileDialog {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn set_title(self, title: impl Into<String>) -> Self {
        Self(self.0.set_title(title))
    }

    pub(crate) fn set_file_name(self, name: impl Into<String>) -> Self {
        Self(self.0.set_file_name(name))
    }

    pub(crate) fn set_directory(self, dir: impl AsRef<Path>) -> Self {
        Self(self.0.set_directory(dir))
    }

    pub(crate) fn add_filter(self, name: impl Into<String>, extensions: &[impl ToString]) -> Self {
        Self(self.0.add_filter(name, extensions))
    }

    pub(crate) fn pick_file(self) -> Option<PathBuf> {
        let _wait = Wait::NativeDialog.begin();
        self.0.pick_file()
    }

    pub(crate) fn pick_files(self) -> Option<Vec<PathBuf>> {
        let _wait = Wait::NativeDialog.begin();
        self.0.pick_files()
    }

    pub(crate) fn pick_folder(self) -> Option<PathBuf> {
        let _wait = Wait::NativeDialog.begin();
        self.0.pick_folder()
    }

    pub(crate) fn save_file(self) -> Option<PathBuf> {
        let _wait = Wait::NativeDialog.begin();
        self.0.save_file()
    }
}

/// `rfd::MessageDialog` with the waiting time recorded.
#[derive(Default)]
pub(crate) struct MessageDialog(rfd::MessageDialog);

impl MessageDialog {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn set_title(self, title: impl Into<String>) -> Self {
        Self(self.0.set_title(title))
    }

    pub(crate) fn set_description(self, text: impl Into<String>) -> Self {
        Self(self.0.set_description(text))
    }

    pub(crate) fn set_buttons(self, buttons: MessageButtons) -> Self {
        Self(self.0.set_buttons(buttons))
    }

    pub(crate) fn show(self) -> MessageDialogResult {
        let _wait = Wait::NativeDialog.begin();
        self.0.show()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn system_dialogs_are_only_opened_through_the_timed_helper() {
        fn visit(dir: &std::path::Path, found: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    visit(&path, found);
                } else if path.extension().is_some_and(|e| e == "rs")
                    && path.file_name().is_some_and(|name| name != "native_dialog.rs")
                {
                    let text = std::fs::read_to_string(&path).unwrap();
                    found.extend(
                        text.lines()
                            .filter(|line| line.contains("rfd::") && !line.trim().starts_with("//"))
                            .map(|line| format!("{}: {}", path.display(), line.trim())),
                    );
                }
            }
        }
        let mut found = Vec::new();
        visit(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut found);
        assert!(found.is_empty(), "use crate::native_dialog instead: {found:#?}");
    }
}
