//! Local identity is only a hint. The planner verifies the executable against
//! Sophon before accepting any change.
use crate::{branch::Branch, paths};
use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
};

const VOICES: [(&str, &str); 4] = [
    ("Chinese", "zh-cn"),
    ("English(US)", "en-us"),
    ("Japanese", "ja-jp"),
    ("Korean", "ko-kr"),
];

#[derive(Debug, Clone, Serialize, Eq, PartialEq)]
pub struct Install {
    pub path: PathBuf,
    pub branch: Branch,
    pub version: String,
    pub sub_channel: u32,
    #[serde(skip)]
    pub config: String,
    #[serde(skip)]
    pub voices: Vec<&'static str>,
}

fn general(text: &str) -> impl Iterator<Item = (&str, Option<(&str, &str)>)> {
    let mut active = false;
    text.split_inclusive('\n').map(move |line| {
        let trimmed = line.trim().trim_start_matches('\u{feff}').trim();
        if trimmed.starts_with('[') {
            active = trimmed.eq_ignore_ascii_case("[General]");
        }
        let field = trimmed
            .split_once('=')
            .filter(|_| active)
            .map(|(k, v)| (k.trim(), v.trim()));
        (line, field)
    })
}

fn identity(text: &str, os: bool) -> Result<(Branch, u32, String)> {
    let mut fields = HashMap::new();
    for (_, key) in general(text) {
        if let Some((k, v)) = key {
            let key = k.to_ascii_lowercase();
            if let Some(prev) = fields.insert(key.clone(), v) {
                ensure!(
                    !matches!(key.as_str(), "channel" | "sub_channel" | "cps") || prev == v,
                    "config.ini 的 {k} 存在冲突，请用官方启动器修复"
                );
            }
        }
    }
    let get = |key: &str| {
        fields
            .get(key)
            .copied()
            .with_context(|| format!("config.ini 缺少 {key}"))
    };
    let sub = get("sub_channel")?
        .parse::<u32>()
        .context("子渠道格式错误")?;
    let channel = get("channel")?.parse::<u32>().context("渠道格式错误")?;
    let branch = match (os, channel, sub) {
        (false, 1, 0 | 1 | 2 | 3 | 6 | 14) | (false, 0, 0 | 1) | (false, 2, 1) => Branch::Cn,
        (false, 14, 0 | 1 | 2 | 6 | 14 | 16) => Branch::Bili,
        (true, 1, 0 | 1 | 2 | 3 | 6) | (true, 0, 0) | (true, 2, 1) => Branch::Os,
        _ => bail!("暂不支持此客户端渠道 {channel}/{sub}"),
    };
    ensure!(
        get("cps")?.eq_ignore_ascii_case(branch.cps()),
        "渠道与 cps 冲突，请用官方启动器检查"
    );
    // Official updates sometimes append a second [General] with just the current version.
    let version = get("game_version")?;
    ensure!(
        version.split('.').count() == 3 && version.split('.').all(|s| s.parse::<u32>().is_ok()),
        "游戏版本号无效"
    );
    Ok((branch, sub, version.to_string()))
}

impl Install {
    pub fn read(path: &Path) -> Result<Self> {
        let path = paths::root(path)?;
        let exe = |b: Branch| -> Result<bool> { Ok(paths::safe(&path, b.exe())?.is_file()) };
        let os = match (exe(Branch::Cn)?, exe(Branch::Os)?) {
            (true, false) => false,
            (false, true) => true,
            (true, true) => bail!("同一目录发现两个客户端程序，请先检查安装"),
            _ => bail!("请选中含 YuanShen.exe 或 GenshinImpact.exe 的游戏目录"),
        };
        let ini = paths::safe(&path, "config.ini")?;
        ensure!(
            ini.metadata().context("游戏目录缺少 config.ini")?.len() <= 1024 * 1024,
            "配置文件过大"
        );
        let config = fs::read_to_string(ini).context("读取 config.ini 失败")?;
        let (branch, sub_channel, version) = identity(&config, os)?;
        ensure!(
            paths::safe(&path, branch.data())?.is_dir(),
            "缺少 {} 游戏数据目录",
            branch.data()
        );
        let mut voices = Vec::new();
        for (name, lang) in VOICES {
            let marker = paths::safe(&path, &format!("Audio_{name}_pkg_version"))?;
            let folder = paths::safe(
                &path,
                &format!("{}/StreamingAssets/AudioAssets/{name}", branch.data()),
            )?;
            if marker.is_file()
                || (folder.is_dir() && fs::read_dir(&folder)?.next().transpose()?.is_some())
            {
                voices.push(lang);
            }
        }
        Ok(Self {
            path,
            branch,
            version,
            sub_channel,
            config,
            voices,
        })
    }

    pub fn for_target(&self, target: Branch) -> String {
        let mut out = String::new();
        let channel = target.channel().to_string();
        for (line, field) in general(&self.config) {
            let value = field.and_then(|(key, _)| match key.to_ascii_lowercase().as_str() {
                "channel" => Some(channel.as_str()),
                "sub_channel" => Some("0"),
                "cps" => Some(target.cps()),
                "game_version" => Some(self.version.as_str()),
                _ => None,
            });
            if let Some(value) = value {
                let (prefix, rest) = line.split_once('=').unwrap();
                out.push_str(prefix);
                out.push('=');
                let whitespace = rest.len() - rest.trim_start().len();
                out.push_str(&rest[..whitespace]);
                out.push_str(value);
                out.push_str(&rest[rest.trim_end().len()..]);
            } else {
                out.push_str(line)
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn repeated_sections_and_bom() -> Result<()> {
        let config="\u{feff}[General]\r\nchannel = 1\r\ncps = mihoyo\r\nsub_channel = 1\r\ngame_version=7.0.0\r\n[General]\r\nuapc={}\r\ngame_version=7.3.0\r\n[Other]\r\nchannel=9".to_string();
        let (branch, sub_channel, version) = identity(&config, false)?;
        assert_eq!(version, "7.3.0");
        let game = Install {
            path: PathBuf::new(),
            branch,
            version,
            sub_channel,
            config,
            voices: vec![],
        };
        let updated = game.for_target(Branch::Bili);
        assert!(
            updated.starts_with(
                "\u{feff}[General]\r\nchannel = 14\r\ncps = bilibili\r\nsub_channel = 0"
            )
        );
        assert!(updated.ends_with("[Other]\r\nchannel=9"));
        assert_eq!(updated.matches("game_version=7.3.0").count(), 2);
        assert_eq!(
            identity(&updated, false)?,
            (Branch::Bili, 0, "7.3.0".into())
        );
        Ok(())
    }
    #[test]
    fn ambiguous_channels_are_rejected() {
        let config = "[General]\nchannel=1\nsub_channel=1\ncps=mihoyo\ngame_version=7.3.0";
        for suffix in [
            "\nchannel=14",
            "\n[General]\nsub_channel=0",
            "\ncps=bilibili",
        ] {
            assert!(identity(&format!("{config}{suffix}"), false).is_err());
        }
    }
}
