//! Exercise real filesystem notifications through the watch command.
#![cfg(all(unix, feature = "watch"))]

use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct WatchProcess(Child);

impl Drop for WatchProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl WatchProcess {
    fn expect_svg(&mut self, output: &Path, label: &str) {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                panic!("watch exited with {status} before rendering {label}");
            }
            if fs::read_to_string(output)
                .is_ok_and(|svg| svg.contains("</svg>") && svg.contains(label))
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for SVG containing {label}"
            );
            std::thread::sleep(Duration::from_millis(30));
        }
    }
}

fn write_graph(path: &Path, label: &str) {
    fs::write(path, format!("flowchart LR\n  A[{label}] --> B\n")).unwrap();
}

#[test]
fn watch_follows_atomic_symlink_switches_and_replacements() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let first = root.join("first/diagram.mmd");
    let second = root.join("second/diagram.mmd");
    fs::create_dir(root.join("first")).unwrap();
    fs::create_dir(root.join("second")).unwrap();
    write_graph(&first, "FirstVersion");
    write_graph(&second, "SecondVersion");
    symlink("first", root.join("current")).unwrap();
    let input = root.join("talk.mmd");
    symlink("current/diagram.mmd", &input).unwrap();
    let output = root.join("preview.svg");

    let mut watch = WatchProcess(
        Command::new(env!("CARGO_BIN_EXE_frankenmermaid"))
            .arg("watch")
            .arg(&input)
            .args(["--format", "svg", "--output"])
            .arg(&output)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    watch.expect_svg(&output, "FirstVersion");

    // Rotate the directory link without touching the input name or its old target.
    symlink("second", root.join("next")).unwrap();
    fs::rename(root.join("next"), root.join("current")).unwrap();
    watch.expect_svg(&output, "SecondVersion");
    write_graph(&second, "EditedSecondVersion");
    watch.expect_svg(&output, "EditedSecondVersion");

    // An editor can replace the user's link itself with a normal file.
    let saved = root.join("editor-save.mmd");
    write_graph(&saved, "SavedAsRegularFile");
    fs::rename(saved, &input).unwrap();
    watch.expect_svg(&output, "SavedAsRegularFile");

    // A publisher can install a dangling link before making a new document available.
    fs::remove_file(&input).unwrap();
    symlink("incoming/diagram.mmd", &input).unwrap();
    fs::create_dir(root.join("incoming")).unwrap();
    write_graph(&root.join("incoming/diagram.mmd"), "PublishedAfterRemoval");
    watch.expect_svg(&output, "PublishedAfterRemoval");
}
