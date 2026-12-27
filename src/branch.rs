use serde::{Deserialize, Serialize};

/// Three distinct PC content distributions. Subchannels are local install metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Branch {
    Cn,
    Bili,
    Os,
}

impl Branch {
    pub fn id(self) -> &'static str {
        match self {
            Self::Cn => "cn",
            Self::Bili => "bili",
            Self::Os => "os",
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Self::Cn => "国服官服",
            Self::Bili => "哔哩哔哩服",
            Self::Os => "国际服",
        }
    }
    pub fn hyp(self) -> &'static str {
        match self {
            Self::Os => "https://sg-hyp-api.hoyoverse.com/hyp/hyp-connect/api",
            _ => "https://hyp-api.mihoyo.com/hyp/hyp-connect/api",
        }
    }
    pub fn sophon(self) -> &'static str {
        match self {
            Self::Os => "https://sg-downloader-api.hoyoverse.com/downloader/sophon_chunk/api",
            _ => "https://downloader-api.mihoyo.com/downloader/sophon_chunk/api",
        }
    }
    pub fn launcher(self) -> &'static str {
        match self {
            Self::Cn => "jGHBHlcOq1",
            Self::Bili => "umfgRO5gh5",
            Self::Os => "VYTpXlbWo8",
        }
    }
    pub fn game(self) -> &'static str {
        match self {
            Self::Cn => "1Z8W5NHUQb",
            Self::Bili => "T2S0Gz4Dr2",
            Self::Os => "gopR6Cufr3",
        }
    }
    pub fn channel(self) -> u32 {
        if self == Self::Bili { 14 } else { 1 }
    }
    pub fn cps(self) -> &'static str {
        if self == Self::Bili {
            "bilibili"
        } else {
            "mihoyo"
        }
    }
    pub fn exe(self) -> &'static str {
        if self == Self::Os {
            "GenshinImpact.exe"
        } else {
            "YuanShen.exe"
        }
    }
    pub fn data(self) -> &'static str {
        if self == Self::Os {
            "GenshinImpact_Data"
        } else {
            "YuanShen_Data"
        }
    }
}
