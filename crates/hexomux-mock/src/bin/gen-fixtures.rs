use std::path::PathBuf;

use hexomux_mock::fixtures::write_fixtures_to_dir;

fn main() {
    let dir = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("fixtures/v1"));

    match write_fixtures_to_dir(&dir) {
        Ok(specs) => {
            println!(
                "Wrote {} golden fixtures to {}:",
                specs.len(),
                dir.display()
            );
            for spec in specs {
                println!(
                    "  {} ({} bytes, {} wire frames, {} logical messages)",
                    spec.name,
                    spec.bytes.len(),
                    spec.wire_frame_count,
                    spec.logical_message_count
                );
            }
        }
        Err(err) => {
            eprintln!("failed to write golden fixtures: {err}");
            std::process::exit(1);
        }
    }
}
