//! 用户可移除并恢复内置预设。只记录稳定标识，不接触个人模板、排序和缩略图。
use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::path::Path;

use crate::i18n::pick;
use crate::templates::{self, Template};

const PREFS: &str = "hidden-presets.json";
const MAX_BYTES: u64 = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PresetCommand {
    Remove(&'static str),
    Restore,
}

fn known(id: &str) -> bool {
    templates::ALL.iter().any(|tpl| tpl.preset_id == Some(id))
}

#[derive(Clone, Default)]
pub(crate) struct PresetVisibility {
    hidden: Vec<&'static str>,
    loading: bool,
}

impl PresetVisibility {
    pub(crate) fn loading() -> Self {
        Self {
            loading: true,
            ..Default::default()
        }
    }

    pub(crate) fn allows(&self, tpl: &Template) -> bool {
        tpl.preset_id
            .is_none_or(|id| !self.loading && !self.hidden.contains(&id))
    }

    pub(crate) fn can_restore(&self) -> bool {
        !self.hidden.is_empty()
    }

    pub(crate) fn permits(&self, command: PresetCommand) -> bool {
        match command {
            PresetCommand::Remove(id) => !self.loading && known(id) && !self.hidden.contains(&id),
            PresetCommand::Restore => self.can_restore(),
        }
    }
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    hidden: BTreeSet<String>,
}

impl Settings {
    fn load(dir: &Path) -> std::io::Result<Self> {
        let file = match std::fs::File::open(dir.join(PREFS)) {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(err) => return Err(err),
        };
        let mut data = Vec::new();
        file.take(MAX_BYTES + 1).read_to_end(&mut data)?;
        if data.len() as u64 > MAX_BYTES {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
        serde_json::from_slice(&data).map_err(Into::into)
    }

    fn view(&self) -> PresetVisibility {
        let hidden = templates::ALL
            .iter()
            .filter_map(|tpl| tpl.preset_id)
            .filter(|&id| self.hidden.contains(id))
            .collect();
        PresetVisibility {
            hidden,
            loading: false,
        }
    }

    fn save(&self, dir: &Path) -> std::io::Result<()> {
        let data = serde_json::to_vec(self)?;
        if data.len() as u64 > MAX_BYTES {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
        let mut staged = super::Staged::write_new(super::staging_path(dir, "json"), |file| {
            file.write_all(&data)?;
            file.sync_all()
        })?;
        std::fs::rename(&staged.0, dir.join(PREFS))?;
        staged.published();
        Ok(())
    }
}

pub(crate) fn read(dir: &Path) -> Result<PresetVisibility, String> {
    Settings::load(dir)
        .map(|settings| settings.view())
        .map_err(|err| {
            format!(
                "{}{err}",
                pick("无法读取预设配置：", "Could not read preset settings: ")
            )
        })
}

/// 在模板后台队列内执行。跨进程更新时先独占、再重读，只合并本次操作。
pub(crate) fn update(dir: &Path, command: PresetCommand) -> Result<PresetVisibility, String> {
    if matches!(command, PresetCommand::Remove(id) if !known(id)) {
        return Err(pick("找不到此预设模板", "Preset not found").into());
    }
    super::ensure_dir(dir)?;
    let failed =
        |err: std::io::Error| format!("{}{err}", pick("未更新预设：", "Presets not updated: "));
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(".presets.lock"))
        .map_err(failed)?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => {
            return Err(pick(
                "预设正在使用，请稍后重试",
                "Preset settings are busy. Try again later.",
            )
            .into());
        }
        Err(err) => return Err(failed(err.into())),
    }
    let mut settings = Settings::load(dir).map_err(failed)?;
    match command {
        PresetCommand::Remove(id) => {
            settings.hidden.insert(id.into());
        }
        // 新版本引入的 ID 原样保留。
        PresetCommand::Restore => settings.hidden.retain(|id| !known(id)),
    }
    settings.save(dir).map_err(failed)?;
    Ok(settings.view())
}

#[cfg(test)]
mod m5p2c_o_preset_store;
