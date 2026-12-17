//! Desktop integration: the app's launcher entry and icon, so KDE shows
//! Continuum in the application launcher and matches its windows (app id
//! [`APP_ID`]) to its name and icon.

use std::path::PathBuf;

pub const APP_ID: &str = "dev.continuum.Continuum";

const ICON: &[u8] = include_bytes!("../ui/icon.svg");

fn entry_path() -> Option<PathBuf> {
  dirs::data_dir().map(|d| d.join(format!("applications/{APP_ID}.desktop")))
}

fn icon_path() -> Option<PathBuf> {
  dirs::data_dir().map(|d| d.join(format!("icons/hicolor/scalable/apps/{APP_ID}.svg")))
}

/// The launcher entry exists and runs this binary.
pub fn installed() -> bool {
  let Ok(exe) = std::env::current_exe() else {
    return false;
  };
  entry_path()
    .and_then(|p| std::fs::read_to_string(p).ok())
    .is_some_and(|text| text.contains(&format!("Exec={}", exe.display())))
}

/// Write `~/.local/share/applications/dev.continuum.Continuum.desktop` for
/// this binary, and the icon.
pub fn install() -> anyhow::Result<PathBuf> {
  let exe = std::env::current_exe()?.canonicalize()?;
  let entry = entry_path().ok_or_else(|| anyhow::anyhow!("no data directory"))?;
  let icon = icon_path().ok_or_else(|| anyhow::anyhow!("no data directory"))?;
  for p in [&entry, &icon] {
    if let Some(dir) = p.parent() {
      std::fs::create_dir_all(dir)?;
    }
  }
  std::fs::write(&icon, ICON)?;
  let text = [
    "[Desktop Entry]".to_string(),
    "Type=Application".into(),
    "Name=Continuum".into(),
    "GenericName=Remote Desktop".into(),
    "Comment=View other computers and host this one".into(),
    format!("Exec={}", exe.display()),
    format!("Icon={APP_ID}"),
    "Terminal=false".into(),
    "Categories=Network;RemoteAccess;".into(),
    "Keywords=remote;desktop;stream;host;viewer;".into(),
    format!("StartupWMClass={APP_ID}"),
    String::new()
  ]
  .join("\n");
  std::fs::write(&entry, text)?;
  Ok(entry)
}
