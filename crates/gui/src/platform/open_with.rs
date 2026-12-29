//! Ask the operating system to open a link or file with an application.

use std::process::Command;

pub(crate) fn open(target: &str) -> Result<(), String> {
    if target.is_empty() || target.starts_with('-') {
        return Err("Expected a link or file path.".into());
    }
    // An application chooser can stay open indefinitely. Wait for the
    // process on a worker so the window remains responsive.
    let target = target.to_owned();
    std::thread::Builder::new()
        .name("open-with".into())
        .spawn(move || {
            if let Err(error) = launch(&target) {
                eprintln!("open_with: {error}");
            }
        })
        .map(|_| ())
        .map_err(|e| e.to_string())
}

fn run(program: &str, args: &[&str]) -> std::io::Result<()> {
    let status = Command::new(program).args(args).status()?;
    if status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(format!(
            "{program} exited with {status}"
        )))
    }
}

#[cfg(target_os = "macos")]
fn launch(target: &str) -> std::io::Result<()> {
    // Pass the target as an argument, never as AppleScript source.
    let script = r#"on run argv
        set chosenApp to choose application as alias
        do shell script "/usr/bin/open -a " & quoted form of (POSIX path of chosenApp) & " -- " & quoted form of (item 1 of argv)
    end run"#;
    run("osascript", &["-e", script, "--", target])
}

#[cfg(windows)]
fn launch(target: &str) -> std::io::Result<()> {
    run("rundll32.exe", &["shell32.dll,OpenAs_RunDLL", target])
}

#[cfg(not(any(target_os = "macos", windows)))]
fn launch(target: &str) -> std::io::Result<()> {
    open_linux(target, run)
}

#[cfg(any(test, not(any(target_os = "macos", windows))))]
fn open_linux(
    target: &str,
    mut invoke: impl FnMut(&str, &[&str]) -> std::io::Result<()>,
) -> std::io::Result<()> {
    // Some versions of gio start successfully but reject the chooser option.
    invoke("gio", &["open", "--ask-always", target]).or_else(|_| invoke("xdg-open", &[target]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::ErrorKind;

    #[test]
    fn a_missing_or_unsuccessful_gio_tries_the_default_handler_once() {
        for failure in [ErrorKind::NotFound, ErrorKind::Other] {
            let target = "/tmp/a file.txt";
            let mut calls = Vec::new();
            open_linux(target, |program, args| {
                calls.push(program.to_owned());
                if program == "gio" {
                    assert_eq!(args, ["open", "--ask-always", target]);
                    Err(failure.into())
                } else {
                    assert_eq!(args, [target]);
                    Ok(())
                }
            })
            .unwrap();
            assert_eq!(calls, ["gio", "xdg-open"]);
        }
    }

    #[test]
    fn successful_gio_opens_only_once_and_fallback_errors_surface() {
        open_linux("https://example.com", |program, _| {
            assert_eq!(program, "gio");
            Ok(())
        })
        .unwrap();
        let error = open_linux("file", |program, _| match program {
            "gio" => Err(ErrorKind::NotFound.into()),
            _ => Err(ErrorKind::PermissionDenied.into()),
        })
        .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::PermissionDenied);
    }
}
