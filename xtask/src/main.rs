mod ios;
mod web;

use std::{env, error::Error, path::Path, process::Command};

type Result = std::result::Result<(), Box<dyn Error>>;

fn main() -> Result {
    env::set_current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap())?;
    let args: Vec<_> = env::args().skip(1).collect();
    match args.as_slice() {
        [task] => dispatch(task),
        _ => Err("usage: cargo xtask <task> (see docs/builds.md)".into()),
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
        "fmt" => run(&mut cargo(&["fmt", "--all", "--", "--check"])),
        "test" => {
            run(&mut cargo(&[
                "nextest",
                "run",
                "-P",
                "ci",
                "--locked",
                "--workspace",
                "--all-features",
            ]))?;
            run(&mut cargo(&[
                "test",
                "--locked",
                "--workspace",
                "--all-features",
                "--doc",
            ]))
        }
        "lint" => {
            run(&mut cargo(&[
                "clippy",
                "--locked",
                "--workspace",
                "--all-targets",
                "--all-features",
                "--",
                "-D",
                "warnings",
            ]))?;
            run(cargo(&[
                "doc",
                "--locked",
                "--workspace",
                "--all-features",
                "--no-deps",
            ])
            .env("RUSTDOCFLAGS", "-D warnings"))
        }
        "coverage" => run(&mut cargo(&[
            "llvm-cov",
            "nextest",
            "--locked",
            "--workspace",
            "--all-features",
        ])),
        "check-features" => {
            for features in ["", "alloc", "serde", "std"] {
                run(&mut cargo(&[
                    "check",
                    "--locked",
                    "-p",
                    "bulb-core",
                    "--no-default-features",
                    "--features",
                    features,
                ]))?;
            }
            run(&mut cargo(&[
                "test",
                "--locked",
                "-p",
                "bulb-client",
                "--no-default-features",
            ]))
        }
        "web" => web::build(),
        "smoke-web" => web::smoke(),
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
        "ci" => {
            for check in [
                "fmt",
                "lint",
                "test",
                "check-features",
                "coverage",
                "web",
                "smoke-web",
            ] {
                dispatch(check)?;
            }
            if ios::SUPPORTED {
                ios::check()?;
                ios::package_device()?;
            } else {
                eprintln!(
                    "Skipping Apple builds and Swift tests (require Apple silicon and Xcode)"
                );
            }
            Ok(())
        }
        _ => Err(format!("unknown task {task:?} (see docs/builds.md)").into()),
    }
}
