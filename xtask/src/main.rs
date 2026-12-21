mod ios;

use std::{env, error::Error, path::Path, process::Command};

type Result = std::result::Result<(), Box<dyn Error>>;

fn main() -> Result {
    env::set_current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap())?;
    let args: Vec<_> = env::args().skip(1).collect();
    match args.as_slice() {
        [task] => dispatch(task),
        _ => Err("usage: cargo xtask <ios|xcode|ipa|check-ios>".into()),
    }
}

fn run(cmd: &mut Command) -> Result {
    eprintln!("+ {cmd:?}");
    let status = cmd.status()?;
    if !status.success() {
        return Err(format!("{cmd:?} exited with {status}").into());
    }
    Ok(())
}

fn cargo(args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO"));
    cmd.args(args);
    cmd
}

fn dispatch(task: &str) -> Result {
    match task {
        "ios" => ios::framework(),
        "xcode" => {
            ios::framework()?;
            run(Command::new("open").arg("apps/ios/ChristmasBulb.xcodeproj"))
        }
        "ipa" => {
            ios::framework()?;
            ios::package_device()
        }
        "check-ios" => ios::check(),
        _ => Err(format!("unknown task {task:?} (see docs/builds.md)").into()),
    }
}
