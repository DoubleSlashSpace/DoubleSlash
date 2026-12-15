use anyhow::Result;
use std::path::Path;

/// Icon index in the installer exe of the red stable icon (resource ID 2, see build.rs).
#[cfg(windows)]
const STABLE_ICON_INDEX: u32 = 1;
/// Icon index in the installer exe of the blue nightly icon (resource ID 3, see build.rs).
#[cfg(windows)]
const NIGHTLY_ICON_INDEX: u32 = 2;

/// `IconLocation` for a launcher shortcut: blue for the nightly channel, red for stable.
#[cfg(windows)]
fn shortcut_icon_location(installer_exe: &str, nightly: bool) -> String {
    let index = if nightly {
        NIGHTLY_ICON_INDEX
    } else {
        STABLE_ICON_INDEX
    };
    format!("{installer_exe},{index}")
}

/// Create shortcuts that point to the installer exe as the launcher.
/// The shortcut target is `<installer_exe> --launch` so it checks for
/// updates and launches the latest installed version without shortcut rewrites.
/// A nightly launcher's shortcuts show the blue icon, a stable one's the red icon.
#[cfg(windows)]
pub fn create_shortcuts_for_launcher(installer_exe: &Path, nightly: bool) -> Result<()> {
    if !installer_exe.exists() {
        anyhow::bail!("Installer not found at {}", installer_exe.display());
    }
    let exe_str = installer_exe.to_string_lossy();
    let icon = shortcut_icon_location(&exe_str, nightly);
    let working_dir = installer_exe
        .parent()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();

    // Start Menu shortcut
    let appdata = std::env::var("APPDATA").unwrap_or_default();
    let start_menu =
        std::path::PathBuf::from(&appdata).join("Microsoft\\Windows\\Start Menu\\Programs");
    if start_menu.exists() {
        let lnk = start_menu.join("DoubleSlash.lnk");
        create_lnk_shortcut(&lnk, &exe_str, "--launch", &working_dir, &icon)?;
    }

    // Desktop shortcut
    if let Some(desktop) = dirs::desktop_dir() {
        let lnk = desktop.join("DoubleSlash.lnk");
        create_lnk_shortcut(&lnk, &exe_str, "--launch", &working_dir, &icon)?;
    }

    Ok(())
}

#[cfg(not(windows))]
pub fn create_shortcuts_for_launcher(installer_exe: &Path, _nightly: bool) -> Result<()> {
    if let Some(data_home) = dirs::data_dir() {
        let apps_dir = data_home.join("applications");
        std::fs::create_dir_all(&apps_dir)?;
        let desktop_entry = format!(
            "[Desktop Entry]\n\
             Type=Application\n\
             Name=DoubleSlash\n\
             Comment=Private Voice & Chat\n\
             Exec={} --launch\n\
             Terminal=false\n\
             Categories=Network;Chat;\n",
            installer_exe.display()
        );
        std::fs::write(apps_dir.join("doubleslash.desktop"), desktop_entry)?;
    }
    Ok(())
}

#[cfg(windows)]
fn create_lnk_shortcut(
    lnk_path: &Path,
    target: &str,
    arguments: &str,
    working_dir: &str,
    icon_location: &str,
) -> Result<()> {
    use std::process::Command;

    let script = format!(
        r#"$ws = New-Object -ComObject WScript.Shell; $s = $ws.CreateShortcut('{}'); $s.TargetPath = '{}'; $s.Arguments = '{}'; $s.WorkingDirectory = '{}'; $s.IconLocation = '{}'; $s.Description = 'DoubleSlash - Private Voice & Chat'; $s.Save()"#,
        lnk_path.to_string_lossy().replace('\'', "''"),
        target.replace('\'', "''"),
        arguments.replace('\'', "''"),
        working_dir.replace('\'', "''"),
        icon_location.replace('\'', "''"),
    );

    let output = Command::new("powershell")
        .args(["-NoProfile", "-Command", &script])
        .output()?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        eprintln!(
            "Warning: shortcut creation failed for {}: {}",
            lnk_path.display(),
            stderr.trim()
        );
    }
    Ok(())
}

#[cfg(windows)]
pub fn remove_shortcuts() -> Result<()> {
    // Desktop shortcut
    if let Some(desktop) = dirs::desktop_dir() {
        let lnk = desktop.join("DoubleSlash.lnk");
        if lnk.exists() {
            std::fs::remove_file(&lnk)?;
        }
    }

    // Start Menu shortcut
    let appdata = std::env::var("APPDATA").unwrap_or_default();
    let programs =
        std::path::PathBuf::from(appdata).join("Microsoft\\Windows\\Start Menu\\Programs");
    let start_menu = programs.join("DoubleSlash.lnk");
    if start_menu.exists() {
        std::fs::remove_file(&start_menu)?;
    }

    Ok(())
}

#[cfg(not(windows))]
pub fn remove_shortcuts() -> Result<()> {
    if let Some(data_home) = dirs::data_dir() {
        let desktop_entry = data_home.join("applications/doubleslash.desktop");
        if desktop_entry.exists() {
            std::fs::remove_file(&desktop_entry)?;
        }
    }
    Ok(())
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn shortcut_icon_follows_channel() {
        let exe = r"C:\Users\me\AppData\Local\DoubleSlash\doubleslash-installer.exe";
        assert_eq!(shortcut_icon_location(exe, false), format!("{exe},1"));
        assert_eq!(shortcut_icon_location(exe, true), format!("{exe},2"));
    }
}
