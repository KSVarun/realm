use clap::Parser;
use dialoguer::{theme::ColorfulTheme, MultiSelect, Select, console::Term};
use indicatif::{ProgressBar, ProgressStyle};
use chrono::Local;
use regex::Regex;
use std::{
    fs::OpenOptions,
    io::{BufRead, BufReader, Write},
    path::PathBuf,
    process::{Command, Stdio},
    time::Duration,
};

/// CLI tool to browse Android files via ADB and copy them to Mac
#[derive(Parser, Debug)]
#[command(author, version, about)]
struct Args {
    /// Starting path on Android (default: /sdcard)
    #[arg(short, long, default_value = "/sdcard")]
    android_path: String,

    /// Destination path on Mac (required)
    #[arg(short, long)]
    destination: PathBuf,
}

fn adb_list_files(path: &str) -> Vec<String> {
    // use `ls -p` so results are just names (directories end with '/')
    let cmd = format!("ls -p {}", path);
    let output = Command::new("adb")
        .args(["shell", &cmd])
        .output()
        .expect("Failed to run `adb shell ls`");

    if !output.status.success() {
        eprintln!(
            "adb ls failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        return vec![];
    }

    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn join_android_path(dir: &str, name: &str) -> String {
    let name_clean = name.trim_end_matches('/');
    if dir == "/" {
        format!("/{}", name_clean)
    } else {
        format!("{}/{}", dir.trim_end_matches('/'), name_clean)
    }
}

/// Pull a single src (android path) to dest (mac path). Returns true on success.
fn pull_with_progress(src: &str, dest: &PathBuf, log_file: &mut std::fs::File) -> bool {
    // Regex to capture percent numbers in adb stderr lines (e.g. " 12%")
    let pct_re = Regex::new(r"(?P<pct>\d{1,3})%").unwrap();

    // Prepare per-file progress bar (0..100)
    let per_pb = ProgressBar::new(100);
    per_pb.set_style(
        ProgressStyle::with_template("{msg} {bar:40.cyan/blue} {percent}%")
            .unwrap()
            .progress_chars("=>-"),
    );
    per_pb.set_message(format!("{}", src));
    per_pb.enable_steady_tick(Duration::from_millis(80));

    let mut child = Command::new("adb")
        .args(["pull", src, &dest.display().to_string()])
        .stderr(Stdio::piped())
        .spawn()
        .expect("Failed to start adb pull");

    if let Some(stderr) = child.stderr.take() {
        let mut reader = BufReader::new(stderr);
        // Read stderr line-by-line and update percentage if present.
        // Note: adb may sometimes output progress with carriage-returns without newline;
        // the line-based approach will still work for many devices. If your device uses
        // carriage-returns only, we can upgrade to a byte-wise parser later.
        let mut buf = String::new();
        loop {
            buf.clear();
            match reader.read_line(&mut buf) {
                Ok(0) => break, // EOF
                Ok(_) => {
                    let line = buf.trim();
                    if let Some(cap) = pct_re.captures(line) {
                        if let Some(m) = cap.name("pct") {
                            if let Ok(v) = m.as_str().parse::<u64>() {
                                per_pb.set_position(v.min(100));
                            }
                        }
                    }
                    // continue reading
                }
                Err(_) => break,
            }
        }
    }

    let status = child.wait().expect("Failed to wait on adb pull");
    per_pb.finish_and_clear();

    if status.success() {
        println!("✅ Pulled {}", src);
        writeln!(log_file, "[{}] SUCCESS: {}", Local::now(), src).ok();
        true
    } else {
        eprintln!("❌ Failed to pull {}", src);
        writeln!(log_file, "[{}] FAILED: {}", Local::now(), src).ok();
        false
    }
}

fn main() {
    let args = Args::parse();

    let mut current_path = args.android_path.clone();
    let mut marked_files: Vec<String> = Vec::new();

    let mut log_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open("adb_transfer_log.txt")
        .expect("Unable to open log file");

    loop {
        let entries = adb_list_files(&current_path);
        if entries.is_empty() {
            eprintln!("No files found at {} or `adb ls` failed.", current_path);
            return;
        }

        // Menu options + entries
        let mut menu_items = vec![
            String::from("[Mark Files]"),
            String::from("[View & Pull All Marked]"),
            String::from("[Clear Marked List]"),
            String::from("[..] Go Up"),
            String::from("[Exit]"),
        ];
        menu_items.extend(entries.clone());

        let prompt = format!(
            "Browsing: {}    |    Marked: {} items",
            current_path,
            marked_files.len()
        );

        let selection = Select::with_theme(&ColorfulTheme::default())
            .with_prompt(prompt)
            .items(&menu_items)
            .default(0)
            .interact_on_opt(&Term::stderr())
            .unwrap_or(None);

        match selection {
            None => {
                // user pressed ESC or cancelled
                println!("Exiting.");
                return;
            }
            Some(idx) => {
                let choice = &menu_items[idx];

                match choice.as_str() {
                    "[Mark Files]" => {
                        // present a multi-select of current entries
                        let selected = match MultiSelect::with_theme(&ColorfulTheme::default())
                            .with_prompt("Select files/folders to mark (SPACE to toggle, ENTER to confirm)")
                            .items(&entries)
                            .interact()
                        {
                            Ok(v) => v,
                            Err(_) => {
                                println!("Marking cancelled.");
                                Vec::new()
                            }
                        };

                        for sel_idx in selected {
                            let path = join_android_path(&current_path, &entries[sel_idx]);
                            if !marked_files.contains(&path) {
                                marked_files.push(path.clone());
                                println!("Marked: {}", path);
                            } else {
                                println!("Already marked: {}", path);
                            }
                        }
                    }

                    "[View & Pull All Marked]" => {
                        if marked_files.is_empty() {
                            println!("No files marked.");
                            continue;
                        }

                        println!("Starting pull of {} items to {} ...", marked_files.len(), args.destination.display());

                        // overall progress (count of files)
                        let overall_pb = ProgressBar::new(marked_files.len() as u64);
                        overall_pb.set_style(
                            ProgressStyle::with_template("Overall {pos}/{len} [{bar:40.green/white}]")
                                .unwrap()
                                .progress_chars("=>-"),
                        );

                        for file in &marked_files {
                            // pull and update overall
                            let _ok = pull_with_progress(file, &args.destination, &mut log_file);
                            overall_pb.inc(1);
                        }

                        overall_pb.finish_and_clear();
                        println!("✅ All marked files processed.");
                        // clear marked list after pull (keeps behavior consistent)
                        marked_files.clear();
                    }

                    "[Clear Marked List]" => {
                        marked_files.clear();
                        println!("Marked list cleared.");
                    }

                    "[..] Go Up" => {
                        if current_path != "/" {
                            if let Some(pos) = current_path.rfind('/') {
                                current_path = if pos == 0 {
                                    "/".to_string()
                                } else {
                                    current_path[..pos].to_string()
                                };
                            }
                        }
                    }

                    "[Exit]" => {
                        println!("Exiting.");
                        return;
                    }

                    other => {
                        // If ends with '/', consider it a folder entry -> navigate into it
                        if other.ends_with('/') {
                            current_path = join_android_path(&current_path, other);
                        } else {
                            println!("Not a folder. Use [Mark Files] to select files for pulling.");
                        }
                    }
                }
            }
        }
    }
}
