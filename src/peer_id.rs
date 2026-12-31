//! 客户端表和识别顺序移植自 app.js 中的 @huggycn/bittorrent-peerid@1.3.4。
//! Copyright (c) Travis Fischer and WebTorrent, LLC. MIT 许可全文见 LICENSE。

use percent_encoding::percent_decode_str;

#[derive(Debug)]
pub struct Client<'a> {
    origin: &'a str,
    name: &'static str,
    version: Version,
}

impl<'a> Client<'a> {
    fn new(origin: &'a str, name: &'static str, version: Version) -> Self {
        Self {
            origin,
            name,
            version,
        }
    }

    pub fn matches(&self, keywords: &[String]) -> bool {
        keywords.iter().any(|word| {
            if word.eq_ignore_ascii_case("unknown") {
                self.name == "unknown"
            } else {
                !word.is_empty() && self.origin.contains(word)
            }
        })
    }
}

// 匹配只借用 ID。需要逐条记录时才解析版本、分配日志字符串。
pub fn label(id: &[u8; 20]) -> String {
    let client = classify(id);
    let version = client.version.format(id);
    [client.origin, client.name, &version]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

#[derive(Debug)]
enum Version {
    Literal(&'static str),
    Spirit,
    Comet { lord: bool },
    Four,
    Three,
    TwoPairs,
    SkipFirst,
    Mnemonic,
    Deluge,
    Transmission,
    WebTorrent,
    Unspecified,
}

impl Version {
    fn format(self, id: &[u8; 20]) -> String {
        let [a, b, c, d] = [id[3], id[4], id[5], id[6]]
            .map(|x| if x.is_ascii_graphic() { x as char } else { '?' });
        match self {
            Self::Literal(value) => value.into(),
            Self::Spirit => id[1].max(1).to_string(),
            Self::Comet { lord } => {
                let width = if lord && id[4] != 0 { 1 } else { 2 };
                format!("{}.{:0width$}", id[4], id[5])
            }
            Self::Four => format!("{a}.{b}.{c}.{d}"),
            Self::Three => format!("{a}.{b}.{c}"),
            Self::TwoPairs => format!("{a}{b}.{c}{d}"),
            Self::SkipFirst => format!("{b}.{c}{d}"),
            Self::Mnemonic => {
                let suffix = match d {
                    'B' => " Beta",
                    'A' => " Alpha",
                    _ => "",
                };
                format!("{a}.{b}.{c}{suffix}")
            }
            Self::Deluge if c.is_ascii_digit() => format!("{a}.{b}.{c}"),
            Self::Deluge => {
                let minor = "ABCDE".find(c).map_or(-1, |i| i as i32);
                format!("{a}.{b}.1{minor}")
            }
            Self::Transmission if a == '0' && b == '0' && c == '0' => format!("0.{d}"),
            Self::Transmission if a == '0' && b == '0' => format!("0.{c}{d}"),
            Self::Transmission => format!(
                "{a}.{b}{c}{}",
                if matches!(d, 'Z' | 'X') { "+" } else { "" }
            ),
            Self::WebTorrent => {
                let major = if a == '0' {
                    b.to_string()
                } else {
                    format!("{a}{b}")
                };
                let minor = if c == '0' {
                    d.to_string()
                } else {
                    format!("{c}{d}")
                };
                format!("{major}.{minor}")
            }
            Self::Unspecified => String::new(),
        }
    }
}

pub fn decode(encoded: &str) -> Option<[u8; 20]> {
    if !(20..=60).contains(&encoded.len()) {
        return None;
    }
    let mut bytes = percent_decode_str(encoded);
    let mut id = [0; 20];
    for byte in &mut id {
        *byte = bytes.next()?;
    }
    bytes.next().is_none().then_some(id)
}

pub fn classify(id: &[u8]) -> Client<'_> {
    use Version::{Literal, Unspecified};
    // peerId 是二进制，直接按字节检查前缀，避免非 UTF-8 字节改变偏移。
    if id.ends_with(b"UDP0") || id.ends_with(b"HTTPBT") {
        return spirit_or_comet(id).unwrap_or_else(|| Client::new("", "BitSpirit?", Unspecified));
    }
    let code = id
        .get(1..3)
        .and_then(|s| std::str::from_utf8(s).ok())
        .unwrap_or("");
    let az = id.starts_with(b"-")
        && (id.get(7) == Some(&b'-') || matches!(code, "FG" | "LH" | "NE" | "KT" | "SP"));
    if az && let Some((name, version)) = az_client(code) {
        if code == "ZT" && id.get(8..).is_some_and(|s| s.starts_with(b"bLAde")) {
            return Client::new("", "Unknown [Fake: ZipTorrent]", version);
        }
        if code == "lt" {
            return Client::new("", "libTorrent (Rakshasa) / rTorrent*", version);
        }
        return Client::new(code, name, version);
    }

    if id.get(5) == Some(&b'-')
        && (id[1].is_ascii_digit() || id[1] == b'-')
        && !id[1..5].windows(2).any(|w| w[0] == b'-' && w[1] != b'-')
        && let Some((origin, name)) = shadow_client(id[0])
    {
        return Client::new(origin, name, Unspecified);
    }
    if id.get(7) == Some(&b'-') && id[2] == b'-' && (id[4] == b'-' || id[5] == b'-') {
        match id[0] {
            b'M' => return Client::new("M", "Mainline", Unspecified),
            b'Q' => return Client::new("Q", "Queen Bee", Unspecified),
            _ => {}
        }
    }
    if let Some(client) = spirit_or_comet(id) {
        return client;
    }
    for &(offset, prefix, name, version) in SIMPLE {
        if id.get(offset..).is_some_and(|s| s.starts_with(prefix)) {
            return Client::new(name, name, Literal(version));
        }
    }
    match id.iter().take(20).position(|&b| b != 0) {
        Some(0)
            if id.len() >= 20
                && !id[..16].contains(&0)
                && (0..4).all(|i| id[i + 16] == id[i] ^ id[15 - i]) =>
        {
            Client::new("", "Shareaza", Unspecified)
        }
        Some(9) if id[9..].starts_with(&[3, 3, 3]) => {
            Client::new("I2PSnark", "I2PSnark", Unspecified)
        }
        Some(12) if id[12..].starts_with(b"aa") => {
            Client::new("Experimental", "Experimental", Literal("3.2.1b2"))
        }
        Some(12) => Client::new("Mainline", "Mainline", Unspecified),
        _ => Client::new(if az { code } else { "" }, "unknown", Unspecified),
    }
}

fn spirit_or_comet(id: &[u8]) -> Option<Client<'static>> {
    if id.get(2..4) == Some(b"BS") {
        return Some(Client::new("BS", "BitSpirit", Version::Spirit));
    }
    let lord = id.get(6..10) == Some(b"LORD");
    let name = match (id.get(..4)?, lord) {
        (b"exbc", false) => "BitComet",
        (b"exbc", true) => "BitLord",
        (b"FUTB", false) => "BitComet (Solidox Mod)",
        (b"FUTB", true) => "BitLord (Solidox Mod)",
        (b"xUTB", false) => "BitComet (Mod 2)",
        (b"xUTB", true) => "BitLord (Mod 2)",
        _ => return None,
    };
    Some(Client::new(name, name, Version::Comet { lord }))
}

fn az_client(code: &str) -> Option<(&'static str, Version)> {
    use Version::*;
    Some(match code {
        "A~" => ("Ares", Four),
        "AG" => ("Ares", Four),
        "AN" => ("Ares", Four),
        "AR" => ("Ares", Four),
        "AV" => ("Avicora", Four),
        "AX" => ("BitPump", TwoPairs),
        "AT" => ("Artemis", Four),
        "AZ" => ("Vuze", Four),
        "BB" => ("BitBuddy", Unspecified),
        "BC" => ("BitComet", SkipFirst),
        "BE" => ("BitTorrent SDK", Four),
        "BF" => ("BitFlu", Unspecified),
        "BG" => ("BTG", Four),
        "bk" => ("BitKitten (libtorrent)", Four),
        "BR" => ("BitRocket", Unspecified),
        "BS" => ("BTSlave", Four),
        "BT" => ("BitTorrent", Mnemonic),
        "BW" => ("BitWombat", Four),
        "BX" => ("BittorrentX", Four),
        "CB" => ("Shareaza Plus", Four),
        "CD" => ("Enhanced CTorrent", TwoPairs),
        "CT" => ("CTorrent", Unspecified),
        "DP" => ("Propogate Data Client", Four),
        "DE" => ("Deluge", Deluge),
        "EB" => ("EBit", Four),
        "ES" => ("Electric Sheep", Three),
        "FC" => ("FileCroc", Four),
        "FG" => ("FlashGet", SkipFirst),
        "FX" => ("Freebox BitTorrent", Four),
        "FT" => ("FoxTorrent/RedSwoosh", Four),
        "GR" => ("GetRight", Unspecified),
        "GS" => ("GSTorrent", Four),
        "HL" => ("Halite", Three),
        "HN" => ("Hydranode", Four),
        "KG" => ("KGet", Four),
        "KT" => ("KTorrent", Unspecified),
        "LC" => ("LeechCraft", Four),
        "LH" => ("LH-ABC", Four),
        "LK" => ("linkage", Three),
        "LP" => ("Lphant", TwoPairs),
        "LT" => ("libtorrent (Rasterbar)", Unspecified),
        "lt" => ("libTorrent (Rakshasa)", Unspecified),
        "LW" => ("LimeWire", Unspecified),
        "MO" => ("MonoTorrent", Four),
        "MP" => ("MooPolice", Three),
        "MR" => ("Miro", Four),
        "MT" => ("MoonlightTorrent", Four),
        "NE" => ("BT Next Evolution", Three),
        "NX" => ("Net Transport", Four),
        "OS" => ("OneSwarm", Four),
        "OT" => ("OmegaTorrent", Four),
        "PC" => ("CacheLogic", Unspecified),
        "PT" => ("Popcorn Time", Four),
        "PD" => ("Pando", Four),
        "PE" => ("PeerProject", Four),
        "pX" => ("pHoeniX", Four),
        "qB" => ("qBittorrent", Deluge),
        "QD" => ("qqdownload", Four),
        "RT" => ("Retriever", Four),
        "RZ" => ("RezTorrent", Four),
        "S~" => ("Shareaza alpha/beta", Four),
        "SB" => ("SwiftBit", Four),
        "SD" => ("迅雷在线 (Xunlei)", Four),
        "SG" => ("GS Torrent", Four),
        "SN" => ("ShareNET", Four),
        "SP" => ("BitSpirit", Three),
        "SS" => ("SwarmScope", Four),
        "ST" => ("SymTorrent", Unspecified),
        "st" => ("SharkTorrent", Four),
        "SZ" => ("Shareaza", Four),
        "TG" => ("Torrent GO", Four),
        "TN" => ("Torrent.NET", Four),
        "TR" => ("Transmission", Transmission),
        "TS" => ("TorrentStorm", Four),
        "TT" => ("TuoTu", Three),
        "UL" => ("uLeecher!", Four),
        "UE" => ("µTorrent Embedded", Mnemonic),
        "UT" => ("µTorrent", Mnemonic),
        "UM" => ("µTorrent Mac", Mnemonic),
        "UW" => ("µTorrent Web", Mnemonic),
        "WD" => ("WebTorrent Desktop", WebTorrent),
        "WT" => ("Bitlet", Four),
        "WW" => ("WebTorrent", WebTorrent),
        "WY" => ("FireTorrent", Four),
        "VG" => ("哇嘎 (Vagaa)", Four),
        "XL" => ("迅雷在线 (Xunlei)", Four),
        "XT" => ("XanTorrent", Four),
        "XF" => ("Xfplay", Unspecified),
        "XX" => ("XTorrent", Unspecified),
        "XC" => ("XTorrent", Unspecified),
        "ZT" => ("ZipTorrent", Four),
        "7T" => ("aTorrent", Four),
        "ZO" => ("Zona", Four),
        "#@" => ("Invalid PeerID", Four),
        _ => return None,
    })
}

fn shadow_client(code: u8) -> Option<(&'static str, &'static str)> {
    Some(match code {
        b'A' => ("A", "ABC"),
        b'O' => ("O", "Osprey Permaseed"),
        b'Q' => ("Q", "BTQueue"),
        b'R' => ("R", "Tribler"),
        b'S' => ("S", "Shad0w"),
        b'T' => ("T", "BitTornado"),
        b'U' => ("U", "UPnP NAT"),
        _ => return None,
    })
}

// 偏移、匹配前缀、客户端名称、固定版本。按原表顺序匹配。
const SIMPLE: &[(usize, &[u8], &str, &str)] = &[
    (0, b"-UT170-", "µTorrent", "1.7.0 RC"),
    (0, b"Azureus", "Azureus", "1"),
    (5, b"Azureus", "Azureus", "2.0.3.2"),
    (0, b"-aria2-", "Aria", "2"),
    (0, b"PRC.P---", "BitTorrent Plus!", "II"),
    (0, b"P87.P---", "BitTorrent Plus!", ""),
    (0, b"S587Plus", "BitTorrent Plus!", ""),
    (0, b"AZ2500BT", "BitTyrant (Azureus Mod)", ""),
    (0, b"BLZ", "Blizzard Downloader", ""),
    (10, b"BG", "BTGetit", ""),
    (0, b"btuga", "BTugaXP", ""),
    (5, b"BTuga", "BTugaXP", ""),
    (0, b"oernu", "BTugaXP", ""),
    (0, b"BTDWV-", "Deadman Walking", ""),
    (0, b"Deadman Walking-", "Deadman", ""),
    (0, b"Ext", "External Webseed", ""),
    (0, b"-G3", "G3 Torrent", ""),
    (0, b"271-", "GreedBT", "2.7.1"),
    (0, b"arclight", "Hurricane Electric", ""),
    (0, b"-WS", "HTTP Seed", ""),
    (0, b"10-------", "JVtorrent", ""),
    (0, b"LIME", "Limewire", ""),
    (0, b"martini", "Martini Man", ""),
    (0, b"Pando", "Pando", ""),
    (0, b"PEERAPP", "PeerApp", ""),
    (4, b"btfans", "SimpleBT", ""),
    (0, b"a00---0", "Swarmy", ""),
    (0, b"a02---0", "Swarmy", ""),
    (0, b"T00---0", "Teeweety", ""),
    (0, b"346-", "TorrentTopia", ""),
    (0, b"DansClient", "XanTorrent", ""),
    (0, b"-MG1", "MediaGet", ""),
    (0, b"-MG21", "MediaGet", "2.1"),
    (0, b"S3-", "Amazon AWS S3", ""),
    (0, b"DNA", "BitTorrent DNA", ""),
    (0, b"OP", "Opera", ""),
    (0, b"O", "Opera", ""),
    (0, b"Mbrst", "Burst!", ""),
    (0, b"turbobt", "TurboBT", ""),
    (0, b"btpd", "BT Protocol Daemon", ""),
    (0, b"Plus", "Plus!", ""),
    (0, b"XBT", "XBT", ""),
    (0, b"-BOW", "BitsOnWheels", ""),
    (0, b"eX", "eXeem", ""),
    (0, b"-ML", "MLdonkey", ""),
    (0, b"BitLet", "Bitlet", ""),
    (0, b"AP", "AllPeers", ""),
    (0, b"BTM", "BTuga Revolution", ""),
    (2, b"RS", "Rufus", ""),
    (2, b"BM", "BitMagnet", ""),
    (0, b"QVOD", "QVOD", ""),
    (0, b"TB", "Top-BT", ""),
    (0, b"TIX", "Tixati", ""),
    (0, b"-FL", "folx", ""),
    (0, b"-UM", "µTorrent Mac", ""),
    (0, b"-UT", "µTorrent", ""),
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn decoded(s: &str) -> Vec<u8> {
        percent_decode_str(s).collect()
    }

    #[test]
    fn default_codes_and_safe_clients() {
        let c = Config::default();
        for code in &c.block {
            let id = decode(&format!("%2D{code}0012%2Dabcdef012345")).unwrap();
            let client = classify(&id);
            assert_eq!(client.origin, *code);
            assert!(client.matches(&c.block));
            assert!(client.matches(&c.monitor));
        }
        for id in [
            "-qB4600-",
            "-UT3300-",
            "-TR3000-",
            "-LT1220-",
            "-LT2070-",
            "-RN0000-",
            "-DE1234-",
            "-WW0123-",
            "-WS0000-",
            "exbc%00%01",
        ] {
            let bytes = decoded(id);
            let client = classify(&bytes);
            assert!(!client.matches(&c.block), "{client:?}");
        }
        assert_eq!(
            label(b"-XL0012-123456789012"),
            "XL 迅雷在线 (Xunlei) 0.0.1.2"
        );
        assert_eq!(label(b"-XF0000-123456789012"), "XF Xfplay");
    }

    #[test]
    fn unknown_is_a_separate_match() {
        let rule = ["uNkNoWn".to_owned()];
        for id in [
            "",
            "short",
            "%2DX%ZZ",
            "%0G",
            "%FF",
            "-BN0001-",
            &"%00".repeat(20),
        ] {
            assert!(classify(&decoded(id)).matches(&rule), "{id}");
        }
        let client = classify(b"-QN1234-");
        assert!(client.matches(&["QN".into()]));
        assert!(!client.matches(&["qn".into()]));
        assert!(!Client::new("unknown", "known", Version::Unspecified).matches(&rule));
        assert!(classify(b"-WS").matches(&["TT".into()]));
    }

    #[test]
    fn legacy_and_binary_formats() {
        for (id, origin, name) in [
            ("-FG1234x", "FG", "FlashGet"),
            ("-lt1234-", "", "libTorrent (Rakshasa) / rTorrent*"),
            ("-ZT1000-bLAde", "", "Unknown [Fake: ZipTorrent]"),
            ("T1234-", "T", "BitTornado"),
            ("M1-2-3--", "M", "Mainline"),
            ("-XL1234-UDP0", "", "BitSpirit?"),
            ("%00%01BSxxxHTTPBT", "BS", "BitSpirit"),
            ("exbc%01%02LORD", "BitLord", "BitLord"),
            ("-aria2-", "Aria", "Aria"),
            ("1234567890BG", "BTGetit", "BTGetit"),
            ("-MG21", "MediaGet", "MediaGet"),
        ] {
            let bytes = decoded(id);
            let client = classify(&bytes);
            assert_eq!((client.origin, client.name), (origin, name), "{id}");
        }
        assert_eq!(
            classify(&decoded(&("%00".repeat(9) + "%03%03%03"))).name,
            "I2PSnark"
        );
    }

    #[test]
    fn log_versions_preserve_legacy_formats() {
        assert_eq!(label(b"exbc\x01\x02LORD0123456789"), "BitLord BitLord 1.2");
        assert_eq!(
            label(b"exbc\x01\x0201234567890123"),
            "BitComet BitComet 1.02"
        );
        assert_eq!(label(b"\x00\x03BS1234567890123456"), "BS BitSpirit 3");
        assert_eq!(label(b"-aria2-1234567890123"), "Aria Aria 2");
    }

    #[test]
    fn arbitrary_short_ids_do_not_panic() {
        for id in [
            "-ZT0000-bLAde",
            "T1234-",
            "M1-2-3--",
            "-qB0000-",
            "exbc",
            "abc%ffUDP0",
        ] {
            for i in 0..=id.len() {
                classify(&decoded(&id[..i]));
            }
        }
    }
}
