//! Explicit local installs use the same staging area and commit as downloads.
use super::*;

/// Install the running release package. Never guess between two installed apps.
pub fn install_desktop() -> Result<PathBuf> {
    ensure!(!cfg!(debug_assertions), "install a release build");
    let home = std::env::home_dir()
        .filter(|p| p.is_absolute())
        .context("missing home directory")?;
    let exe = std::env::current_exe()?.canonicalize()?;
    #[cfg(target_os = "macos")]
    {
        ensure!(
            exe.ends_with(MAC_EXE),
            "run --install from the packaged tracti.app"
        );
        let source = exe.ancestors().nth(3).unwrap();
        let target = mac_target(&home.join("Applications"), Path::new("/Applications"))?;
        install(Package::Mac, source, &target)?;
        Ok(target)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let data = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| home.join(".local/share"));
        let target = home.join(".local/bin").join(BINARY);
        install(Package::Linux, &exe, &target)?;
        launcher(&target, &data)
            .context("installed executable but could not install Linux launcher")?;
        Ok(target)
    }
}

#[cfg(any(target_os = "macos", test))]
fn mac_target(user: &Path, system: &Path) -> Result<PathBuf> {
    let user = user.join(BUNDLE);
    let system = system.join(BUNDLE);
    if system.try_exists()? {
        ensure!(
            !user.try_exists()?,
            "two Tracti apps found in ~/Applications and /Applications"
        );
        Ok(system)
    } else {
        Ok(user)
    }
}

fn install(package: Package, source: &Path, target: &Path) -> Result<()> {
    let parent = target.parent().context("missing install directory")?;
    fs::create_dir_all(parent)?;
    let existing = if target.try_exists()? {
        let exe = match package {
            Package::Mac => {
                verify_bundle(target).context("existing app is not a valid Tracti installation")?;
                parent.join(MAC_EXE)
            }
            _ => target.to_owned(),
        };
        let original = Installation::at(package, exe)?;
        if target.canonicalize()? == source {
            return Ok(());
        }
        Some(original)
    } else {
        None
    };
    let dir = staging_dir(target)?;
    let staged = dir.path().join(package.name());
    match package {
        Package::Mac => {
            verify_bundle(source)?;
            for file in MAC_FILES {
                let relative = Path::new(file).strip_prefix(BUNDLE)?;
                copy_file(
                    &source.join(relative),
                    &dir.path().join(file),
                    file == MAC_EXE,
                )?;
            }
            verify_bundle(&staged)?;
        }
        _ => copy_file(source, &staged, true)?,
    }
    if let Some(original) = existing {
        Prepared { dir, original }.install()
    } else {
        renameat_with(CWD, staged, CWD, target, RenameFlags::NOREPLACE)
            .context("cannot install Tracti")
    }
}

fn copy_file(source: &Path, dest: &Path, executable: bool) -> Result<()> {
    let meta = fs::symlink_metadata(source)?;
    ensure!(meta.is_file() && meta.len() > 0, "invalid source file");
    fs::create_dir_all(dest.parent().unwrap())?;
    let mut file = File::create_new(dest)?;
    ensure!(
        io::copy(&mut File::open(source)?, &mut file)? == meta.len(),
        "incomplete package"
    );
    file.set_permissions(fs::Permissions::from_mode(if executable {
        0o755
    } else {
        0o644
    }))?;
    file.sync_all()?;
    Ok(())
}

#[cfg(any(not(target_os = "macos"), test))]
fn launcher(target: &Path, data: &Path) -> Result<()> {
    use std::io::Write;
    let path = target.to_str().context("launcher requires a UTF-8 path")?;
    ensure!(!path.contains(char::is_control), "invalid launcher path");
    // Desktop entries apply string escaping before Exec quoting and field codes.
    let exe = path
        .replace('\\', r"\\\\")
        .replace('"', r#"\\""#)
        .replace('$', r"\\$")
        .replace('`', r"\\`")
        .replace('%', "%%");
    // GLib checks the first word for existence before expanding %% to %.
    // Keep the direct launch unless a literal percent needs that expansion.
    let prefix = if path.contains('%') {
        "/usr/bin/env "
    } else {
        ""
    };
    let entry = format!(
        "[Desktop Entry]\nType=Application\nName=Tracti\nExec={prefix}\"{exe}\"\nIcon={APP_ID}\nStartupWMClass={APP_ID}\nTerminal=false\nCategories=Development;\n"
    );
    for (name, bytes) in [
        (
            format!("icons/hicolor/256x256/apps/{APP_ID}.png"),
            include_bytes!("../../../../assets/icon-256.png").as_slice(),
        ),
        (format!("applications/{APP_ID}.desktop"), entry.as_bytes()),
    ] {
        let path = data.join(name);
        let parent = path.parent().unwrap();
        fs::create_dir_all(parent)?;
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        file.write_all(bytes)?;
        file.as_file()
            .set_permissions(fs::Permissions::from_mode(0o644))?;
        file.persist(path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_install_upgrades_and_refreshes_the_same_launcher() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("build");
        let dest = tmp.path().join("New Home/bin").join(BINARY);
        for bytes in [b"v1", b"v2"] {
            fs::write(&source, bytes).unwrap();
            install(Package::Linux, &source, &dest).unwrap();
            assert_eq!(fs::read(&dest).unwrap(), bytes);
            launcher(&dest, tmp.path()).unwrap();
        }
        let entry =
            fs::read_to_string(tmp.path().join(format!("applications/{APP_ID}.desktop"))).unwrap();
        assert!(entry.contains(&format!("Exec=\"{}\"", dest.display())));
        assert!(entry.contains(&format!("StartupWMClass={APP_ID}")));
        assert_eq!(fs::read_dir(dest.parent().unwrap()).unwrap().count(), 1);
        fs::write(&source, []).unwrap();
        assert!(install(Package::Linux, &source, &dest).is_err());
        assert_eq!(fs::read(&dest).unwrap(), b"v2");
    }

    #[test]
    fn launcher_quotes_paths_without_interpreting_field_codes() {
        let data = tempfile::tempdir().unwrap();
        let path = Path::new(r#"/home/a $b"%U\dir/tracti-desktop"#);
        launcher(path, data.path()).unwrap();
        let entry =
            fs::read_to_string(data.path().join(format!("applications/{APP_ID}.desktop"))).unwrap();
        assert!(entry.lines().any(|line| {
            line == r#"Exec=/usr/bin/env "/home/a \\$b\\"%%U\\\\dir/tracti-desktop""#
        }));
        assert!(launcher(Path::new("/home/a\nb/tracti-desktop"), data.path()).is_err());
    }

    #[test]
    fn mac_uses_the_existing_location_and_rejects_two_copies() {
        let tmp = tempfile::tempdir().unwrap();
        let user = tmp.path().join("user");
        let system = tmp.path().join("system");
        assert_eq!(mac_target(&user, &system).unwrap(), user.join(BUNDLE));
        fs::create_dir_all(system.join(BUNDLE)).unwrap();
        assert_eq!(mac_target(&user, &system).unwrap(), system.join(BUNDLE));
        fs::create_dir_all(user.join(BUNDLE)).unwrap();
        assert!(mac_target(&user, &system).is_err());
    }
}

// macOS CI exercises actual code signing, APFS directory exchange and a
// Foundation bookmark without editing a user's Dock or installed applications.
#[cfg(all(test, target_os = "macos"))]
#[test]
fn signed_local_and_downloaded_updates_preserve_a_finder_bookmark() -> Result<()> {
    use std::process::Command;
    let root = tempfile::tempdir()?;
    let base = root.path().canonicalize()?;
    let source = base.join("build").join(BUNDLE);
    let dest = base.join(BUNDLE);
    let contents = source.join("Contents");
    fs::create_dir_all(contents.join("MacOS"))?;
    fs::create_dir_all(contents.join("Resources"))?;
    fs::write(
        contents.join("Info.plist"),
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
        <plist version="1.0"><dict>
        <key>CFBundleIdentifier</key><string>{APP_ID}</string>
        <key>CFBundlePackageType</key><string>APPL</string>
        <key>CFBundleExecutable</key><string>{BINARY}</string>
        <key>CFBundleVersion</key><string>1</string>
        </dict></plist>"#
        ),
    )?;
    let main = base.join("main.c");
    fs::write(&main, "int main(void) { return 0; }")?;
    assert!(
        Command::new("/usr/bin/cc")
            .arg(main)
            .arg("-o")
            .arg(contents.join("MacOS").join(BINARY))
            .status()?
            .success()
    );
    let sign = |version: &str| -> Result<()> {
        fs::write(contents.join("Resources/AppIcon.icns"), version)?;
        assert!(
            Command::new("/usr/bin/codesign")
                .args(["--force", "--sign", "-"])
                .arg(&source)
                .status()?
                .success()
        );
        Ok(())
    };
    let bookmark = |mode: &str| -> Result<()> {
        let script = base.join("bookmark.swift");
        fs::write(
            &script,
            r#"
import Foundation
let app = URL(fileURLWithPath: CommandLine.arguments[1], isDirectory: true)
let file = app.deletingLastPathComponent().appendingPathComponent("pin")
if CommandLine.arguments[2] == "save" {
    try app.bookmarkData(options: [], includingResourceValuesForKeys: nil, relativeTo: nil).write(to: file)
} else {
    var stale = false
    let resolved = try URL(resolvingBookmarkData: Data(contentsOf: file), options: [.withoutUI],
                           relativeTo: nil, bookmarkDataIsStale: &stale)
    precondition(resolved.path == app.path && !stale)
}
"#,
        )?;
        assert!(
            Command::new("/usr/bin/swift")
                .arg(script)
                .arg(&dest)
                .arg(mode)
                .status()?
                .success()
        );
        Ok(())
    };
    sign("first")?;
    install(Package::Mac, &source, &dest)?;
    let inode = fs::metadata(&dest)?.ino();
    bookmark("save")?;
    sign("source rebuild")?;
    install(Package::Mac, &source, &dest)?;
    verify_bundle(&dest)?;
    assert_eq!(fs::metadata(&dest)?.ino(), inode);
    assert_eq!(
        fs::read(dest.join("Contents/Resources/AppIcon.icns"))?,
        b"source rebuild"
    );
    bookmark("check")?;

    sign("download")?;
    let archive = Command::new("/usr/bin/tar")
        .env("COPYFILE_DISABLE", "1")
        .args(["-czf", "-", "-C"])
        .arg(source.parent().unwrap())
        .arg(BUNDLE)
        .output()?;
    assert!(archive.status.success());
    let installation = Installation::at(Package::Mac, base.join(MAC_EXE))?;
    let digest = format!("{:x}", Sha256::digest(&archive.stdout));
    installation.stage(&archive.stdout, &digest)?.install()?;
    verify_bundle(&dest)?;
    assert_eq!(fs::metadata(&dest)?.ino(), inode);
    bookmark("check")?;
    fs::write(contents.join("Resources/AppIcon.icns"), "unsigned")?;
    assert!(install(Package::Mac, &source, &dest).is_err());
    assert_eq!(
        fs::read(dest.join("Contents/Resources/AppIcon.icns"))?,
        b"download"
    );
    Ok(())
}
