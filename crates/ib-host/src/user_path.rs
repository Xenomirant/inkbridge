//! Windows: puts the folder of `inkbridge-host.exe` on the user's `PATH`
//! (`HKCU\Environment`, no admin), so `inkbridge-host` works in new
//! terminals, for people and agents. The app's installer runs
//! `inkbridge-host --add-to-path` and, on uninstall, `--remove-from-path`.

/// `path` (a `;`-separated list) with `dir` added at the end, or `None`
/// if it is there already (ignoring case and a trailing `\`).
pub fn with_dir(path: &str, dir: &str) -> Option<String> {
    if entries(path).any(|e| same(e, dir)) {
        return None;
    }
    let mut out: Vec<&str> = entries(path).collect();
    out.push(dir);
    Some(out.join(";"))
}

/// `path` without `dir`, or `None` if it isn't there.
pub fn without_dir(path: &str, dir: &str) -> Option<String> {
    if !entries(path).any(|e| same(e, dir)) {
        return None;
    }
    Some(
        entries(path)
            .filter(|e| !same(e, dir))
            .collect::<Vec<_>>()
            .join(";"),
    )
}

fn entries(path: &str) -> impl Iterator<Item = &str> {
    path.split(';').filter(|e| !e.trim().is_empty())
}

fn same(a: &str, b: &str) -> bool {
    let trim = |s: &str| s.trim().trim_end_matches('\\').to_lowercase();
    trim(a) == trim(b)
}

#[cfg(windows)]
pub use os::{add, remove};

#[cfg(windows)]
mod os {
    use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, LPARAM, WPARAM};
    use windows::Win32::System::Registry::{
        HKEY_CURRENT_USER, REG_EXPAND_SZ, RRF_NOEXPAND, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ,
        RegGetValueW, RegSetKeyValueW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        HWND_BROADCAST, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_SETTINGCHANGE,
    };
    use windows::core::{HSTRING, w};

    const KEY: &str = "Environment";
    const VALUE: &str = "Path";

    /// The folder of this program.
    fn this_dir() -> anyhow::Result<String> {
        let exe = std::env::current_exe()?;
        let dir = exe
            .parent()
            .ok_or_else(|| anyhow::anyhow!("{} has no folder", exe.display()))?;
        Ok(dir.display().to_string())
    }

    /// The user's `Path`, unexpanded; empty if it isn't set.
    fn read() -> anyhow::Result<String> {
        let mut bytes = 0u32;
        let flags = RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND;
        // SAFETY: a size query (no buffer); the names are live HSTRINGs.
        let sized = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                &HSTRING::from(KEY),
                &HSTRING::from(VALUE),
                flags,
                None,
                None,
                Some(&mut bytes),
            )
        };
        if sized == ERROR_FILE_NOT_FOUND {
            return Ok(String::new());
        }
        sized.ok()?;
        let mut buf = vec![0u16; (bytes as usize).div_ceil(2) + 1];
        let mut bytes = u32::try_from(buf.len() * 2)?;
        // SAFETY: `buf` has room for `bytes` bytes, which the call updates.
        unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                &HSTRING::from(KEY),
                &HSTRING::from(VALUE),
                flags,
                None,
                Some(buf.as_mut_ptr().cast()),
                Some(&mut bytes),
            )
            .ok()?;
        }
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Ok(String::from_utf16_lossy(&buf[..len]))
    }

    /// Writes the user's `Path` and tells running programs (Explorer, so
    /// new terminals) that it changed.
    fn write(path: &str) -> anyhow::Result<()> {
        let data: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
        let bytes = u32::try_from(data.len() * 2)?;
        // SAFETY: `data` is NUL-terminated UTF-16 of `bytes` bytes; the
        // names are live HSTRINGs.
        unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                &HSTRING::from(KEY),
                &HSTRING::from(VALUE),
                REG_EXPAND_SZ.0,
                Some(data.as_ptr().cast()),
                bytes,
            )
            .ok()?;
        }
        // SAFETY: a broadcast with a static string; the timeout keeps a
        // hung window from blocking us.
        unsafe {
            SendMessageTimeoutW(
                HWND_BROADCAST,
                WM_SETTINGCHANGE,
                WPARAM(0),
                LPARAM(w!("Environment").as_ptr() as isize),
                SMTO_ABORTIFHUNG,
                2000,
                None,
            );
        }
        Ok(())
    }

    /// Adds this program's folder; whether it was missing.
    pub fn add() -> anyhow::Result<bool> {
        match super::with_dir(&read()?, &this_dir()?) {
            Some(path) => write(&path).map(|()| true),
            None => Ok(false),
        }
    }

    /// Removes this program's folder; whether it was there.
    pub fn remove() -> anyhow::Result<bool> {
        match super::without_dir(&read()?, &this_dir()?) {
            Some(path) => write(&path).map(|()| true),
            None => Ok(false),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_folder_is_added_once_and_removed_alone() {
        let dir = r"C:\Users\a\AppData\Local\Inkbridge";
        let path = r"%USERPROFILE%\bin;C:\Tools\";
        let added = with_dir(path, dir).unwrap();
        assert_eq!(added, format!(r"%USERPROFILE%\bin;C:\Tools\;{dir}"));
        assert_eq!(with_dir(&added, &dir.to_uppercase()), None, "already there");
        assert_eq!(with_dir(&format!("{added}\\"), dir), None);
        assert_eq!(without_dir(&added, dir).unwrap(), path);
        assert_eq!(without_dir(path, dir), None);
        assert_eq!(with_dir("", dir).unwrap(), dir);
        assert_eq!(with_dir(";;", dir).unwrap(), dir);
    }
}
