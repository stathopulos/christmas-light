use crate::{cargo, run, Result};
use std::{fs, path::Path, process::Command};

pub const SUPPORTED: bool = cfg!(all(target_os = "macos", target_arch = "aarch64"));

pub fn framework() -> Result {
    if !SUPPORTED {
        return Err("the XCFramework requires Apple silicon and Xcode".into());
    }
    let mut xcode = Command::new("xcodebuild");
    xcode.arg("-create-xcframework");
    let mut build = cargo(&[
        "build",
        "--locked",
        "-p",
        "bulb-ffi",
        "--release",
        "--target-dir",
        "target",
    ]);
    for target in [
        "aarch64-apple-ios",
        "aarch64-apple-ios-sim",
        "aarch64-apple-darwin",
    ] {
        build.args(["--target", target]);
        xcode.args([
            "-library",
            &format!("target/{target}/release/libbulb_ffi.a"),
            "-headers",
            "crates/bulb-ffi/include",
        ]);
    }

    run(&mut build)?;

    // Keep the working framework until its replacement has been built.
    let dir = Path::new("apps/ios/Frameworks");
    fs::create_dir_all(dir)?;
    let stage = tempfile::tempdir_in(dir)?;
    let name = "BulbFFI.xcframework";
    let built = stage.path().join(name);
    let dest = dir.join(name);
    run(xcode.arg("-output").arg(&built))?;
    if !built.join("Info.plist").is_file() {
        return Err("missing XCFramework Info.plist".into());
    }
    install(stage, &built, &dest)
}

fn install(stage: tempfile::TempDir, built: &Path, dest: &Path) -> Result {
    let backup = stage.path().join("previous");
    let replace = dest.try_exists()?;
    if replace {
        fs::rename(dest, &backup)?;
    }
    if let Err(err) = fs::rename(built, dest) {
        if replace && fs::rename(&backup, dest).is_err() {
            return Err(format!(
                "install failed ({err}), recover previous framework from {}",
                stage.keep().join("previous").display()
            )
            .into());
        }
        return Err(err.into());
    }
    Ok(())
}

#[test]
fn failed_install_restores_previous_framework() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("BulbFFI.xcframework");
    fs::create_dir(&dest).unwrap();
    fs::write(dest.join("Info.plist"), "old").unwrap();
    let stage = tempfile::tempdir_in(dir.path()).unwrap();
    let missing = stage.path().join("missing");
    assert!(install(stage, &missing, &dest).is_err());
    assert_eq!(fs::read_to_string(dest.join("Info.plist")).unwrap(), "old");
}

pub fn check() -> Result {
    framework()?;
    // SwiftPM and Xcode read the same framework but use separate build directories.
    let mut tests = Command::new("swift")
        .args(["test", "--package-path", "apps/ios"])
        .spawn()?;
    let build = build_app(
        "apps/ios/build/CI",
        "Debug",
        "generic/platform=iOS Simulator",
    );
    // Reap the test process even when the simulator build fails.
    let status = tests.wait()?;
    if !status.success() {
        return Err(format!("swift test exited with {status}").into());
    }
    build
}

fn build_app(derived_data: &str, configuration: &str, destination: &str) -> Result {
    run(Command::new("xcodebuild").args([
        "-project",
        "apps/ios/ChristmasBulb.xcodeproj",
        "-scheme",
        "ChristmasBulb",
        "-derivedDataPath",
        derived_data,
        "-configuration",
        configuration,
        "-destination",
        destination,
        "CODE_SIGNING_ALLOWED=NO",
        "COMPILER_INDEX_STORE_ENABLE=NO",
        "build",
    ]))
}

pub fn package_device() -> Result {
    let dir = "apps/ios/build/Device";
    build_app(dir, "Release", "generic/platform=iOS")?;
    let app = Path::new(dir).join("Build/Products/Release-iphoneos/ChristmasBulb.app");
    let stage = tempfile::tempdir_in("target")?;
    let payload = stage.path().join("Payload/ChristmasBulb.app");
    run(Command::new("ditto").arg("--norsrc").arg(app).arg(&payload))?;
    let name = "ChristmasBulb-unsigned.ipa";
    run(Command::new("zip")
        .current_dir(stage.path())
        .args(["-qry", name, "Payload"]))?;
    fs::rename(stage.path().join(name), Path::new("target").join(name))?;
    Ok(())
}
