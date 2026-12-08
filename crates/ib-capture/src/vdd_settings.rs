//! The Virtual Display Driver's settings and monitors, as plain data: what
//! the Windows backend (`windows_virtual.rs`) decides, kept apart from the
//! OS calls so it is tested on every OS.

use ib_protocol::Region;

/// How many monitors the driver has: one per tablet that is an extra
/// screen at the same time. Installs by Inkbridge before 2026-12 have one,
/// and the host raises it the first time it shows a monitor.
pub const MONITORS: u32 = 2;

/// Refresh rate of the modes we add.
const REFRESH: u32 = 60;

/// Modes a tablet commonly needs, each with its turn, written at install
/// time; others are added when a tablet asks for them.
pub const COMMON_MODES: &[(u32, u32)] = &[
    (1920, 1080),
    (1080, 1920),
    (1920, 1200),
    (1200, 1920),
    (1920, 1088),
    (1088, 1920),
    (2560, 1600),
    (1600, 2560),
    (2000, 1200),
    (1200, 2000),
    (2560, 1440),
    (1440, 2560),
];

/// The driver's settings file with `count` monitors and `modes`.
pub fn settings_xml(count: u32, modes: &[(u32, u32)], gpu: &str) -> String {
    use std::fmt::Write as _;
    let mut xml = String::from(
        "<?xml version='1.0' encoding='utf-8'?>\n<!-- Written by Inkbridge. -->\n<vdd_settings>\n",
    );
    let _ = writeln!(
        xml,
        "    <monitors>\n        <count>{count}</count>\n    </monitors>"
    );
    let _ = writeln!(
        xml,
        "    <gpu>\n        <friendlyname>{gpu}</friendlyname>\n    </gpu>"
    );
    let _ = writeln!(
        xml,
        "    <global>\n        <g_refresh_rate>{REFRESH}</g_refresh_rate>\n    </global>"
    );
    xml.push_str("    <resolutions>\n");
    for (w, h) in modes {
        let _ = writeln!(
            xml,
            "        <resolution>\n            <width>{w}</width>\n            <height>{h}</height>\n            <refresh_rate>{REFRESH}</refresh_rate>\n        </resolution>"
        );
    }
    xml.push_str(
        "    </resolutions>\n    <options>\n        <CustomEdid>false</CustomEdid>\n        \
         <PreventSpoof>false</PreventSpoof>\n        <EdidCeaOverride>false</EdidCeaOverride>\n        \
         <HardwareCursor>true</HardwareCursor>\n        <SDR10bit>false</SDR10bit>\n        \
         <HDRPlus>false</HDRPlus>\n        <logging>false</logging>\n        \
         <debuglogging>false</debuglogging>\n    </options>\n</vdd_settings>\n",
    );
    xml
}

/// The number between `<tag>` and `</tag>` in `block`, if any.
fn value(block: &str, tag: &str) -> Option<u32> {
    let start = block.find(&format!("<{tag}>"))? + tag.len() + 2;
    let end = block[start..].find(&format!("</{tag}>"))? + start;
    block[start..end].trim().parse().ok()
}

/// Modes listed in a settings file (ours, or the driver's rewrite of it).
pub fn settings_modes(xml: &str) -> Vec<(u32, u32)> {
    xml.split("<resolution>")
        .skip(1)
        .filter_map(|block| Some((value(block, "width")?, value(block, "height")?)))
        .collect()
}

/// The monitor count in a settings file. A file without one (or none at
/// all) counts as one monitor, as the driver has at least one.
pub fn settings_count(xml: &str) -> u32 {
    xml.split_once("<monitors>")
        .and_then(|(_, rest)| value(rest.split("</monitors>").next()?, "count"))
        .unwrap_or(1)
        .max(1)
}

/// What the driver needs before it can show a monitor with some mode.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Needs {
    /// New settings to write, if they change.
    pub settings: Option<String>,
    /// The mode is new to the driver.
    pub new_mode: bool,
    /// The driver gets more monitors: from the count it has now (in the
    /// file, or fewer running) to the count it will have.
    pub more_monitors: Option<(u32, u32)>,
}

impl Needs {
    /// Whether the driver must reread its settings (`RELOAD_DRIVER`).
    pub fn reload(&self) -> bool {
        self.settings.is_some() || self.more_monitors.is_some()
    }

    /// Why, for the log.
    pub fn reason(&self) -> String {
        match (self.new_mode, self.more_monitors) {
            (true, Some((from, to))) => {
                format!("to add the tablet's shape and go from {from} to {to} monitors")
            }
            (true, None) => "to add the tablet's shape".into(),
            (false, Some((from, to))) => format!("to go from {from} to {to} monitors"),
            (false, None) => "to reread its settings".into(),
        }
    }
}

/// What showing `mode` needs, given the settings file's text and the number
/// of the driver's monitors Windows lists (`running`). The count is raised
/// to [`MONITORS`], never lowered (a user may have set more). A new mode is
/// added with its turn (`h × w`), so turning the tablet needs no second
/// reload, which another tablet's extra screen could refuse; the modes
/// there get their missing turns too, as the driver reloads anyway.
///
/// Monitors the file has but Windows doesn't list (a reload that was
/// written but never sent) ask for one reload per count: none once the
/// driver was reloaded with this count (`reloaded_for`, which the host
/// keeps across its runs), as the driver may have its reasons, each reload
/// is a logged crash, and Windows stops a driver that crashes often. Nor
/// do they when Windows lists none: the driver isn't up yet, and a reload
/// can't help.
pub fn needs(
    settings: &str,
    mode: (u32, u32),
    gpu: &str,
    running: usize,
    reloaded_for: Option<u32>,
) -> Needs {
    let mut modes = settings_modes(settings);
    let count = settings_count(settings);
    let new_mode = !modes.contains(&mode);
    let wanted = count.max(MONITORS);
    if !new_mode && wanted == count {
        let running = u32::try_from(running).unwrap_or(u32::MAX);
        let missing = reloaded_for != Some(count) && running > 0 && running < count;
        return Needs {
            more_monitors: missing.then_some((running, count)),
            ..Needs::default()
        };
    }
    if modes.is_empty() {
        modes.extend_from_slice(COMMON_MODES);
    }
    if !modes.contains(&mode) {
        modes.push(mode);
    }
    for (w, h) in modes.clone() {
        if !modes.contains(&(h, w)) {
            modes.push((h, w));
        }
    }
    Needs {
        settings: Some(settings_xml(wanted, &modes, gpu)),
        new_mode,
        more_monitors: (wanted > count).then_some((count, wanted)),
    }
}

/// The count the driver was last reloaded with, from the host's note of
/// it (empty if there is none).
pub fn reloaded_for(note: &str) -> Option<u32> {
    note.trim().parse().ok()
}

/// One of the driver's monitors as Windows lists it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Monitor {
    /// Windows' number for it (`\\.\DISPLAY3` → 3).
    pub number: u32,
    /// Part of the desktop. Windows may put a monitor there by itself (one
    /// new to it, after the driver starts), so this doesn't mean in use.
    pub attached: bool,
    /// Another tablet's extra screen holds it (not the caller's own).
    pub owned: bool,
}

/// The monitor for the extra screen at `index` (a place below
/// [`MONITORS`]): the `index`-th by number if no other extra screen holds
/// it, else the first one none holds, attached or not. `None` when every
/// monitor is held.
pub fn choose_monitor(monitors: &[Monitor], index: usize) -> Option<u32> {
    let mut sorted = monitors.to_vec();
    sorted.sort_by_key(|m| m.number);
    sorted
        .get(index)
        .filter(|m| !m.owned)
        .or_else(|| sorted.iter().find(|m| !m.owned))
        .map(|m| m.number)
}

/// Monitors on the desktop that no extra screen holds, besides the
/// caller's own (`own`): Windows put them there by itself, and they go
/// off it before a monitor is placed.
pub fn strays(monitors: &[Monitor], own: Option<u32>) -> Vec<u32> {
    monitors
        .iter()
        .filter(|m| m.attached && !m.owned && Some(m.number) != own)
        .map(|m| m.number)
        .collect()
}

/// Where the monitor for the extra screen at `index` goes, `width` pixels
/// wide: the first place right of the computer's own monitors (`real`),
/// the second left of them, both with their top at the main display's.
/// Each touches the computer's monitors only, so one extra screen coming,
/// going or turning never moves the other (Windows closes gaps in the
/// desktop by moving monitors, and the pen and capture of the other tablet
/// would then point at the old place). Further places, which [`MONITORS`]
/// doesn't use, go right of everything (`real` and the other extra
/// screens, `virtual_`). Provisional: the maintainer has not chosen the
/// placement yet.
pub fn place(index: usize, real: &[Region], virtual_: &[Region], width: u32) -> (i32, i32) {
    let right = |all: &mut dyn Iterator<Item = &Region>| {
        all.map(|r| i64::from(r.x) + i64::from(r.width))
            .max()
            .unwrap_or(0)
    };
    let x = match index {
        0 => right(&mut real.iter()),
        1 => {
            let left = real.iter().map(|r| i64::from(r.x)).min().unwrap_or(0);
            left - i64::from(width)
        }
        _ => right(&mut real.iter().chain(virtual_)),
    };
    (
        i32::try_from(x).unwrap_or(if x < 0 { i32::MIN } else { i32::MAX }),
        0,
    )
}

/// Windows' number for a device name (`\\.\DISPLAY3` → 3).
pub fn display_number(device: &str) -> Option<u32> {
    device.rsplit("DISPLAY").next()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_round_trip_their_modes_and_count() {
        let xml = settings_xml(2, &[(1920, 1088), (2560, 1600)], "NVIDIA GeForce RTX 5060");
        assert!(xml.contains("<count>2</count>"));
        assert!(xml.contains("<friendlyname>NVIDIA GeForce RTX 5060</friendlyname>"));
        assert_eq!(settings_modes(&xml), [(1920, 1088), (2560, 1600)]);
        assert_eq!(settings_count(&xml), 2);
        assert_eq!(settings_modes(""), Vec::<(u32, u32)>::new());
        assert_eq!(settings_count(""), 1);
    }

    /// The driver rewrites the file in its own layout; the count is read
    /// from `<monitors>` only.
    #[test]
    fn the_count_is_read_from_the_monitors_block() {
        let driver = "<vdd_settings><gpu><count>7</count></gpu>\
                      <monitors>\n  <count> 3 </count>\n</monitors></vdd_settings>";
        assert_eq!(settings_count(driver), 3);
        assert_eq!(settings_count("<monitors><count>0</count></monitors>"), 1);
        assert_eq!(settings_count("<monitors></monitors><count>4</count>"), 1);
    }

    /// An install by an older version (one monitor) moves to two, keeping
    /// its modes. The driver then needs one reload.
    #[test]
    fn an_older_install_gets_two_monitors() {
        let old = settings_xml(1, COMMON_MODES, "GPU");
        let needs = needs(&old, (1920, 1088), "GPU", 1, None);
        assert!(needs.reload());
        assert!(!needs.new_mode);
        assert_eq!(needs.more_monitors, Some((1, 2)));
        let new = needs.settings.unwrap();
        assert_eq!(settings_count(&new), 2);
        assert_eq!(settings_modes(&new), COMMON_MODES);
    }

    /// Settings already right ask for nothing, also with more monitors than
    /// ours, which are kept.
    #[test]
    fn current_settings_need_nothing() {
        let current = settings_xml(2, COMMON_MODES, "GPU");
        assert_eq!(
            needs(&current, (2560, 1600), "GPU", 2, None),
            Needs::default()
        );
        let more = settings_xml(4, &[(1920, 1080)], "GPU");
        assert!(!needs(&more, (1920, 1080), "GPU", 4, None).reload());
        let new = needs(&more, (800, 1280), "GPU", 4, None);
        assert_eq!(settings_count(&new.settings.unwrap()), 4);
        assert_eq!(new.more_monitors, None);
    }

    /// A new shape is added after the others; an empty or missing file
    /// gets the common shapes too.
    #[test]
    fn a_new_shape_is_added() {
        let current = settings_xml(2, &[(1920, 1200), (1200, 1920)], "GPU");
        let needs_it = needs(&current, (800, 1280), "GPU", 2, None);
        assert!(needs_it.new_mode);
        assert_eq!(needs_it.more_monitors, None);
        assert_eq!(
            settings_modes(&needs_it.settings.unwrap()),
            [(1920, 1200), (1200, 1920), (800, 1280), (1280, 800)]
        );

        let fresh = needs("", (800, 1280), "GPU", 0, None);
        let written = fresh.settings.unwrap();
        assert_eq!(settings_count(&written), MONITORS);
        assert_eq!(settings_modes(&written).len(), COMMON_MODES.len() + 2);
        assert_eq!(fresh.more_monitors, Some((1, 2)));
    }

    /// A shape is added with its turn, so the first turn of a tablet with
    /// an uncommon shape needs no reload: one would be refused while
    /// another tablet is an extra screen. Modes already there get their
    /// turns at the same reload.
    #[test]
    fn a_new_shape_comes_with_its_turn() {
        let current = settings_xml(2, &[(1920, 1080)], "GPU");
        let added = needs(&current, (2732, 2048), "GPU", 2, None);
        let written = added.settings.unwrap();
        assert_eq!(
            settings_modes(&written),
            [(1920, 1080), (2732, 2048), (1080, 1920), (2048, 2732)]
        );
        assert!(!needs(&written, (2048, 2732), "GPU", 2, None).reload());
        // A square shape is its own turn.
        let square = needs(&current, (1000, 1000), "GPU", 2, None);
        let modes = settings_modes(&square.settings.unwrap());
        assert_eq!(modes.iter().filter(|&&m| m == (1000, 1000)).count(), 1);
    }

    /// The installer's shapes turn without a reload too.
    #[test]
    fn common_modes_have_their_turns() {
        for &(w, h) in COMMON_MODES {
            assert!(COMMON_MODES.contains(&(h, w)), "{w}x{h} without its turn");
        }
    }

    /// Monitors in the file but not running (a reload that was written but
    /// never sent) ask for a reload until the driver was reloaded with that
    /// count, also in an earlier run of the host.
    #[test]
    fn missing_monitors_ask_for_one_retry_per_count() {
        let current = settings_xml(2, COMMON_MODES, "GPU");
        let retry = needs(&current, (1920, 1080), "GPU", 1, None);
        assert_eq!(retry.settings, None);
        assert_eq!(retry.more_monitors, Some((1, 2)));
        assert!(retry.reload());
        let note = "2\n";
        assert!(!needs(&current, (1920, 1080), "GPU", 1, reloaded_for(note)).reload());
        // Reloaded with another count: the user set more since.
        let more = settings_xml(3, COMMON_MODES, "GPU");
        assert!(needs(&more, (1920, 1080), "GPU", 2, reloaded_for(note)).reload());
        // None listed: the driver isn't up yet.
        assert!(!needs(&current, (1920, 1080), "GPU", 0, None).reload());
    }

    #[test]
    fn the_reload_note_holds_a_count() {
        assert_eq!(reloaded_for(" 2\r\n"), Some(2));
        assert_eq!(reloaded_for(""), None);
        assert_eq!(reloaded_for("two"), None);
    }

    #[test]
    fn reasons_say_what_changes() {
        let both = Needs {
            settings: Some(String::new()),
            new_mode: true,
            more_monitors: Some((1, 2)),
        };
        assert_eq!(
            both.reason(),
            "to add the tablet's shape and go from 1 to 2 monitors"
        );
        let count = Needs {
            more_monitors: Some((1, 2)),
            ..Needs::default()
        };
        assert_eq!(count.reason(), "to go from 1 to 2 monitors");
    }

    fn monitor(number: u32, attached: bool, owned: bool) -> Monitor {
        Monitor {
            number,
            attached,
            owned,
        }
    }

    /// Each place gets its own monitor while no other extra screen holds
    /// it, and another one when it is held; none when all are held.
    #[test]
    fn a_tablet_gets_a_monitor_nobody_holds() {
        let free = |number| monitor(number, false, false);
        let held = |number| monitor(number, true, true);
        assert_eq!(choose_monitor(&[free(7), free(5)], 0), Some(5));
        assert_eq!(choose_monitor(&[free(7), free(5)], 1), Some(7));
        assert_eq!(choose_monitor(&[held(5), free(7)], 0), Some(7));
        assert_eq!(choose_monitor(&[held(5), free(7)], 1), Some(7));
        assert_eq!(choose_monitor(&[free(5), held(7)], 1), Some(5));
        assert_eq!(choose_monitor(&[held(5), held(7)], 0), None);
        // An older install has one monitor until the driver is reloaded.
        assert_eq!(choose_monitor(&[held(5)], 1), None);
        assert_eq!(choose_monitor(&[], 0), None);
    }

    /// A monitor Windows put on the desktop by itself (after the driver
    /// started) is not in use: a tablet takes it.
    #[test]
    fn a_monitor_windows_attached_is_still_free() {
        let stray = |number| monitor(number, true, false);
        let held = |number| monitor(number, true, true);
        assert_eq!(choose_monitor(&[held(5), stray(7)], 1), Some(7));
        assert_eq!(choose_monitor(&[held(5), stray(7)], 0), Some(7));
        assert_eq!(choose_monitor(&[stray(5), stray(7)], 1), Some(7));
        // A held monitor that is off the desktop for a moment (its tablet
        // is being reshaped) stays held.
        assert_eq!(choose_monitor(&[monitor(5, false, true)], 0), None);
    }

    /// Monitors on the desktop that nobody holds go off it; the caller's
    /// own, held ones and detached ones stay.
    #[test]
    fn strays_are_attached_monitors_nobody_holds() {
        let all = [
            monitor(3, true, false),
            monitor(4, true, true),
            monitor(5, false, false),
            monitor(6, true, false),
        ];
        assert_eq!(strays(&all, None), [3, 6]);
        assert_eq!(strays(&all, Some(6)), [3]);
        assert_eq!(strays(&[], None), Vec::<u32>::new());
    }

    /// The first extra screen goes right of the computer's monitors, the
    /// second left of them, so neither moves when the other changes.
    #[test]
    fn monitors_are_placed_side_by_side() {
        let region = |x, width| Region {
            x,
            y: 0,
            width,
            height: 1080,
        };
        let main = region(0, 2560);
        let first = (1920, 1080);
        assert_eq!(place(0, &[main], &[], first.0), (2560, 0));
        assert_eq!(place(1, &[main], &[region(2560, 1920)], 1200), (-1200, 0));
        // Another real monitor left of the main one.
        let left = region(-1920, 1920);
        assert_eq!(place(0, &[left, main], &[], 1920), (2560, 0));
        assert_eq!(place(1, &[left, main], &[], 1088), (-3008, 0));
        // A third place, if the driver ever had one, goes right of all.
        assert_eq!(
            place(2, &[main], &[region(2560, 1920), region(-1200, 1200)], 800),
            (4480, 0)
        );
        assert_eq!(place(0, &[], &[], 1920), (0, 0));
    }

    #[test]
    fn display_numbers_come_from_device_names() {
        assert_eq!(display_number(r"\\.\DISPLAY12"), Some(12));
        assert_eq!(display_number("nonsense"), None);
    }
}
