// SPDX-License-Identifier: GPL-3.0-or-later
//! Which graphics card Mango draws with (gimbal-manager-prompts/M28, GG10;
//! gimbal-session-prompts/S6-switch-card.md).
//!
//! wlroots picks its main card once, when Mango starts: the boot card,
//! unless `WLR_DRM_DEVICES` lists cards (colon-separated, the first is the
//! main one). The person's choice is in `~/.config/gimbal/graphics.json`:
//! `{"desktopCard":"auto"}` (the card the screens are on) or a card's PCI
//! name, `"pci-0000:03:00.0"`. Every start reads it, so a switch (S6) and the
//! next login both follow it. With one card nothing is set.

use std::path::{Path, PathBuf};

/// One DRM card, from `/sys/class/drm/cardN`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Card {
    /// `card1`.
    pub name: String,
    /// `0000:03:00.0`.
    pub pci: String,
    /// The firmware's boot card.
    pub boot: bool,
    /// Connected screens: `DP-2`, `eDP-1`.
    pub screens: Vec<String>,
}

impl Card {
    pub fn dev(&self) -> String {
        format!("/dev/dri/{}", self.name)
    }
}

/// The person's choice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Choice {
    /// The card the screens are on.
    Auto,
    /// A card by PCI name (`0000:03:00.0`).
    Pci(String),
}

/// `graphics.json`'s `desktopCard` (the file is Gimbal Manager's; only this
/// one string is read, without a JSON library: gimbal-session keeps two
/// dependencies). Anything unreadable is `Auto`.
pub fn parse_choice(text: &str) -> Choice {
    let Some(i) = text.find("\"desktopCard\"") else {
        return Choice::Auto;
    };
    let rest = text[i + "\"desktopCard\"".len()..].trim_start();
    let Some(rest) = rest.strip_prefix(':') else {
        return Choice::Auto;
    };
    let rest = rest.trim_start();
    let Some(rest) = rest.strip_prefix('"') else {
        return Choice::Auto;
    };
    let Some(end) = rest.find('"') else {
        return Choice::Auto;
    };
    let value = &rest[..end];
    match value.strip_prefix("pci-") {
        Some(pci)
            if !pci.is_empty()
                && pci.len() <= 16
                && pci
                    .chars()
                    .all(|c| c.is_ascii_hexdigit() || c == ':' || c == '.') =>
        {
            Choice::Pci(pci.to_string())
        }
        _ => Choice::Auto,
    }
}

/// The card to draw with: the chosen one if it's there; for `Auto`, the card
/// with screens (the boot card among several), else the boot card.
pub fn pick<'a>(cards: &'a [Card], choice: &Choice) -> Option<&'a Card> {
    if let Choice::Pci(pci) = choice
        && let Some(c) = cards.iter().find(|c| &c.pci == pci)
    {
        return Some(c);
    }
    let with_screens: Vec<&Card> = cards.iter().filter(|c| !c.screens.is_empty()).collect();
    with_screens
        .iter()
        .find(|c| c.boot)
        .or(with_screens.first())
        .copied()
        .or_else(|| cards.iter().find(|c| c.boot))
        .or(cards.first())
}

/// `WLR_DRM_DEVICES`: the chosen card first, then the others (their screens
/// keep working). None with fewer than two cards.
pub fn drm_devices(cards: &[Card], choice: &Choice) -> Option<String> {
    if cards.len() < 2 {
        return None;
    }
    let main = pick(cards, choice)?;
    let mut list = vec![main.dev()];
    list.extend(cards.iter().filter(|c| c.name != main.name).map(Card::dev));
    Some(list.join(":"))
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .trim()
        .to_string()
}

/// The cards under `drm` (`/sys/class/drm`), by name.
pub fn cards(drm: &Path) -> Vec<Card> {
    let Ok(entries) = std::fs::read_dir(drm) else {
        return Vec::new();
    };
    let names: Vec<String> = entries
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    let mut out: Vec<Card> = names
        .iter()
        .filter(|n| {
            n.strip_prefix("card")
                .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
        })
        .map(|name| {
            let dir = drm.join(name);
            let device = std::fs::canonicalize(dir.join("device")).unwrap_or_default();
            let mut screens: Vec<String> = names
                .iter()
                .filter_map(|n| n.strip_prefix(&format!("{name}-")))
                .filter(|k| read(&drm.join(format!("{name}-{k}")).join("status")) == "connected")
                .map(str::to_string)
                .collect();
            screens.sort();
            Card {
                name: name.clone(),
                pci: device
                    .file_name()
                    .map(|f| f.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                boot: read(&dir.join("device").join("boot_vga")) == "1",
                screens,
            }
        })
        .collect();
    out.sort_by_key(|c| c.name[4..].parse::<u32>().unwrap_or(u32::MAX));
    out
}

/// `~/.config/gimbal/graphics.json`.
pub fn choice_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config")
        });
    base.join("gimbal").join("graphics.json")
}

/// `/sys/class/drm`, or `GIMBAL_SESSION_DRM_DIR` (tests).
pub fn drm_dir() -> PathBuf {
    std::env::var_os("GIMBAL_SESSION_DRM_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/sys/class/drm"))
}

/// What this start uses: `(WLR_DRM_DEVICES, words for the log and status)`.
/// Nothing when wlroots is told otherwise already (the selftest's headless
/// backend, or the variable set by hand).
pub fn for_start() -> (Option<String>, String) {
    if std::env::var_os("WLR_BACKENDS").is_some() || std::env::var_os("WLR_DRM_DEVICES").is_some() {
        return (None, "set outside gimbal-session".into());
    }
    let choice = parse_choice(&std::fs::read_to_string(choice_path()).unwrap_or_default());
    let cards = cards(&drm_dir());
    let words = match pick(&cards, &choice) {
        Some(c) => format!(
            "{} ({}, {}{})",
            c.name,
            c.pci,
            match &choice {
                Choice::Auto => "the card the screens are on",
                Choice::Pci(_) => "chosen",
            },
            if c.screens.is_empty() {
                String::new()
            } else {
                format!("; screens {}", c.screens.join(" "))
            }
        ),
        None => "no card found".into(),
    };
    (drm_devices(&cards, &choice), words)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(n: u32, pci: &str, boot: bool, screens: &[&str]) -> Card {
        Card {
            name: format!("card{n}"),
            pci: pci.into(),
            boot,
            screens: screens.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn desktop(screens_on_ai: bool) -> Vec<Card> {
        // Kyle's desktop: the AI card (03:00.0), the chipset 7900 (11:00.0),
        // the Ryzen's graphics (79:00.0). The boot card stays where it was.
        let (ai, other): (&[&str], &[&str]) = if screens_on_ai {
            (&["DP-2", "DP-3"], &[])
        } else {
            (&[], &["DP-5", "DP-6"])
        };
        vec![
            card(1, "0000:03:00.0", false, ai),
            card(2, "0000:11:00.0", true, other),
            card(3, "0000:79:00.0", false, &[]),
        ]
    }

    #[test]
    fn auto_follows_the_screens() {
        let cards = desktop(true);
        assert_eq!(pick(&cards, &Choice::Auto).unwrap().pci, "0000:03:00.0");
        assert_eq!(
            drm_devices(&cards, &Choice::Auto).as_deref(),
            Some("/dev/dri/card1:/dev/dri/card2:/dev/dri/card3")
        );
        let cards = desktop(false);
        assert_eq!(
            drm_devices(&cards, &Choice::Auto).as_deref(),
            Some("/dev/dri/card2:/dev/dri/card1:/dev/dri/card3")
        );
    }

    #[test]
    fn a_chosen_card_wins_and_a_missing_one_falls_back() {
        let cards = desktop(false);
        let pick_ai = Choice::Pci("0000:03:00.0".into());
        assert_eq!(pick(&cards, &pick_ai).unwrap().name, "card1");
        let gone = Choice::Pci("0000:aa:00.0".into());
        assert_eq!(pick(&cards, &gone).unwrap().name, "card2");
    }

    #[test]
    fn screens_on_two_cards_or_none_use_the_boot_card() {
        let mut cards = desktop(true);
        cards[1].screens = vec!["HDMI-A-1".into()];
        assert_eq!(pick(&cards, &Choice::Auto).unwrap().name, "card2");
        let none = vec![card(1, "a", false, &[]), card(2, "b", true, &[])];
        assert_eq!(pick(&none, &Choice::Auto).unwrap().name, "card2");
    }

    #[test]
    fn one_card_sets_nothing() {
        let laptop = vec![card(1, "0000:c1:00.0", true, &["eDP-1"])];
        assert_eq!(drm_devices(&laptop, &Choice::Auto), None);
        assert_eq!(drm_devices(&[], &Choice::Auto), None);
    }

    #[test]
    fn the_choice_file() {
        assert_eq!(parse_choice(""), Choice::Auto);
        assert_eq!(parse_choice("{\"desktopCard\": \"auto\"}"), Choice::Auto);
        assert_eq!(
            parse_choice("{\n  \"desktopCard\" : \"pci-0000:03:00.0\"\n}"),
            Choice::Pci("0000:03:00.0".into())
        );
        assert_eq!(
            parse_choice("{\"desktopCard\":\"pci-../../x\"}"),
            Choice::Auto
        );
        assert_eq!(parse_choice("{\"desktopCard\":3}"), Choice::Auto);
    }

    #[test]
    fn cards_from_a_sysfs_tree() {
        let root = std::env::temp_dir().join(format!("gs-gpu-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let drm = root.join("class/drm");
        for (n, pci, boot, conn) in [
            (1, "0000:03:00.0", "0", Some(("DP-2", "connected"))),
            (2, "0000:11:00.0", "1", Some(("DP-5", "disconnected"))),
            (10, "0000:79:00.0", "0", None),
        ] {
            let dev = root.join("devices").join(pci);
            std::fs::create_dir_all(&dev).unwrap();
            std::fs::write(dev.join("boot_vga"), format!("{boot}\n")).unwrap();
            let card = drm.join(format!("card{n}"));
            std::fs::create_dir_all(&card).unwrap();
            std::os::unix::fs::symlink(&dev, card.join("device")).unwrap();
            if let Some((k, status)) = conn {
                let c = drm.join(format!("card{n}-{k}"));
                std::fs::create_dir_all(&c).unwrap();
                std::fs::write(c.join("status"), format!("{status}\n")).unwrap();
            }
        }
        std::fs::create_dir_all(drm.join("renderD128")).unwrap();
        let cards = cards(&drm);
        let names: Vec<&str> = cards.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["card1", "card2", "card10"]);
        assert_eq!(cards[0].screens, vec!["DP-2".to_string()]);
        assert!(cards[1].screens.is_empty() && cards[1].boot);
        assert_eq!(cards[2].pci, "0000:79:00.0");
        assert_eq!(
            drm_devices(&cards, &Choice::Auto).as_deref(),
            Some("/dev/dri/card1:/dev/dri/card2:/dev/dri/card10")
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
