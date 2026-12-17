//! Windows 文件定位与属性。每类操作至多一个在途线程，断线共享盘不阻塞主页。
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::atomic::AtomicBool;

use eframe::egui;
use windows_sys::Win32::{
    System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize},
    UI::Shell::{
        Common::ITEMIDLIST, ILCreateFromPathW, ILFree, SHOP_FILEPATH, SHObjectProperties,
        SHOpenFolderAndSelectItems,
    },
};

use crate::{frame_pipeline::push_floating_toast, i18n::pick, ui_kit::ToastLevel};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ShellAction {
    Reveal,
    Properties,
}

impl ShellAction {
    pub(crate) fn launch(self, ctx: &egui::Context, path: PathBuf) {
        static REVEAL: AtomicBool = AtomicBool::new(false);
        static PROPERTIES: AtomicBool = AtomicBool::new(false);
        let busy = match self {
            Self::Reveal => &REVEAL,
            Self::Properties => &PROPERTIES,
        };
        let wake = ctx.clone();
        let worker = super::spawn_file_action(busy, move || {
            // cidl = 0 时传入文件本身的完整 PIDL，Explorer 打开其父目录并选中它。
            if !self.run(&path, |item| unsafe {
                SHOpenFolderAndSelectItems(item, 0, null(), 0) >= 0
            }) {
                push_floating_toast(
                    &wake,
                    pick(
                        "无法访问文件，请检查路径或重新定位",
                        "File unavailable. Check the path or locate the file again.",
                    ),
                    ToastLevel::Warn,
                    3.0,
                );
            }
        });
        if let Err(message) = worker {
            push_floating_toast(ctx, message, ToastLevel::Warn, 2.0);
        }
    }

    fn run(self, path: &Path, select: impl FnOnce(*const ITEMIDLIST) -> bool) -> bool {
        if !path.is_absolute()
            || path.file_name().is_none()
            || path.as_os_str().as_encoded_bytes().contains(&0)
        {
            return false;
        }
        if !path.is_file() {
            // 文件已移走时仍可进入原目录寻找。
            return self == Self::Reveal
                && path.parent().is_some_and(|folder| {
                    folder.is_dir() && crate::backup_center::open_folder_in_explorer(folder).is_ok()
                });
        }
        let wide: Vec<u16> = super::display_path(path)
            .encode_utf16()
            .chain([0])
            .collect();
        // SAFETY: 在独立 STA 中调用 Shell。宽字符缓冲区在调用期间有效，PIDL 由同一线程释放。
        unsafe {
            if CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32) < 0 {
                return false;
            }
            let ok = match self {
                Self::Properties => {
                    SHObjectProperties(null_mut(), SHOP_FILEPATH as u32, wide.as_ptr(), null()) != 0
                }
                Self::Reveal => {
                    let item = ILCreateFromPathW(wide.as_ptr());
                    if item.is_null() {
                        false
                    } else {
                        let result = select(item);
                        ILFree(item);
                        result
                    }
                }
            };
            CoUninitialize();
            ok
        }
    }
}

#[test]
fn reveal_resolves_file_item_and_falls_back_only_to_an_existing_folder() {
    use windows_sys::Win32::UI::Shell::SHGetPathFromIDListW;
    let env = crate::test_env::TestEnv::new("home-reveal");
    let file = env.path("汇总表 1,2.xls");
    std::fs::write(&file, b"data").unwrap();
    let mut selected = [0_u16; 260];
    assert!(ShellAction::Reveal.run(&file, |item| unsafe {
        SHGetPathFromIDListW(item, selected.as_mut_ptr()) != 0
    }));
    let end = selected.iter().position(|&c| c == 0).unwrap();
    let target = String::from_utf16(&selected[..end]).unwrap();
    assert!(super::same(&file, Path::new(&target)));
    let missing = env.path("moved.xls");
    let unexpected = |_| panic!("no PIDL for missing file");
    assert!(ShellAction::Reveal.run(&missing, unexpected));
    assert!(!ShellAction::Properties.run(&missing, unexpected));
    assert!(!ShellAction::Reveal.run(&env.path("missing/file.xlsx"), unexpected));
}
