//! The `omavry` command-line client for `omavrything`.
//!
//! Uses the shared `omavrything-client` library: `search` over the Unix socket
//! and `status`/`config`/`rescan`/`mount` over D-Bus. Every subcommand supports
//! a human-readable output and, where it makes sense, a `--json` mode for
//! scripting.

use omavrything_client::{DbusClient, SocketClient, is_method_timeout};
use omavrything_core::VERSION;

fn main() {
    // `args_os` + lossy: `std::env::args()` panics (exit 101) on non-UTF-8
    // argv — `omavry search $'\xff\xfe'` died instead of answering. A query
    // is text; lossy conversion turns unencodable bytes into U+FFFD.
    let mut args = std::env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned());
    let command = args.next().unwrap_or_else(|| "help".to_string());
    let rest: Vec<String> = args.collect();

    match command.as_str() {
        "search" => {
            let json = rest.iter().any(|a| a == "--json");
            let query = rest
                .iter()
                .filter(|a| a.as_str() != "--json")
                .cloned()
                .collect::<Vec<_>>()
                .join(" ");
            if query.trim().is_empty() {
                eprint_line("usage: omavry search [--json] <query>");
                std::process::exit(2);
            }
            std::process::exit(search(&query, json));
        }
        "status" => {
            let json = rest.iter().any(|a| a == "--json");
            std::process::exit(status(json));
        }
        "rescan" => match parse_rescan_args(&rest) {
            Ok(root) => std::process::exit(rescan(root.as_deref())),
            Err(usage) => {
                eprint_line(&usage);
                std::process::exit(2);
            }
        },
        "volumes" => {
            let json = rest.iter().any(|a| a == "--json");
            std::process::exit(volumes(json));
        }
        "mount" => match rest.iter().find(|a| !a.starts_with("--")) {
            Some(uuid) => std::process::exit(mount(uuid)),
            None => {
                eprint_line("usage: omavry mount <uuid>");
                std::process::exit(2);
            }
        },
        "mount-volume" => match rest.iter().find(|a| !a.starts_with("--")) {
            Some(device) => std::process::exit(mount_volume(device)),
            None => {
                eprint_line("usage: omavry mount-volume <device>");
                std::process::exit(2);
            }
        },
        "unmount-volume" => match rest.iter().find(|a| !a.starts_with("--")) {
            Some(device) => std::process::exit(unmount_volume(device)),
            None => {
                eprint_line("usage: omavry unmount-volume <device>");
                std::process::exit(2);
            }
        },
        "config" => {
            let mut it = rest.iter();
            let sub = it.next().map(String::as_str).unwrap_or_default();
            match sub {
                "get" => {
                    let json = it.any(|a| a == "--json");
                    std::process::exit(config_get(json));
                }
                "set" => match (it.next(), it.next()) {
                    (Some(key), Some(value)) => std::process::exit(config_set(key, value)),
                    _ => {
                        eprint_line("usage: omavry config set <key> <value>");
                        std::process::exit(2);
                    }
                },
                _ => {
                    eprint_line(
                        "usage: omavry config get [--json] | omavry config set <key> <value>",
                    );
                    std::process::exit(2);
                }
            }
        }
        "help" | "-h" | "--help" => print_help(),
        "-V" | "--version" => {
            // Guarded like every other stdout write: an EPIPE here must exit
            // 0 (the intended code for --version), not panic with 101.
            print_line(&format!("omavry {VERSION}"));
            std::process::exit(0);
        }
        other => {
            eprint_line(&format!("unknown command: {other}"));
            print_help();
            std::process::exit(2);
        }
    }
}

/// Parse the rescan argument list: `--root <path>` or `--root=<path>`, and
/// nothing else.
///
/// Anything else is a usage error (exit 2), not a silent full rescan:
/// `omavry rescan --root` (missing value) and `omavry rescan /data` (a
/// positional this subcommand never accepted) used to fall through to
/// "rescan everything" — the heaviest mutating operation the daemon has,
/// superseding any running scan — with exit 0 and no complaint. A typo must
/// not launch it.
fn parse_rescan_args(args: &[String]) -> Result<Option<String>, String> {
    let mut root: Option<String> = None;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let value = if arg == "--root" {
            match it.next() {
                Some(value) => Some(value.clone()),
                None => {
                    return Err(
                        "usage: omavry rescan [--root <path>] (--root needs a path)".to_string()
                    );
                }
            }
        } else if let Some(value) = arg.strip_prefix("--root=") {
            Some(value.to_string())
        } else {
            return Err(format!(
                "usage: omavry rescan [--root <path>] (unexpected argument: {arg})"
            ));
        };
        // An empty path is never a real root — and the daemon reads an EMPTY
        // root as "all roots", so `--root=` and `--root ''` would launch the
        // heaviest mutating operation there is, exactly like the
        // missing-value case did.
        if value.as_deref() == Some("") {
            return Err("usage: omavry rescan [--root <path>] (--root needs a path)".to_string());
        }
        if value.is_some() && root.is_some() {
            return Err("usage: omavry rescan [--root <path>] (--root given twice)".to_string());
        }
        root = value.or(root);
    }
    Ok(root)
}

/// Write one line to stdout, exiting quietly with 0 on a broken pipe.
///
/// `omavry search … | head` closes the pipe after `head` exits; the default
/// Rust behaviour is to panic with "failed printing to stdout: Broken pipe".
/// Standard Unix tools exit 0 in that situation, so we do the same.
fn print_line(line: &str) {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    if writeln!(out, "{line}").is_err() {
        std::process::exit(0);
    }
}

/// Write one line to stderr, ignoring write errors.
///
/// The stdout incident (`print_line`/`print_summary`, this file) was fixed for
/// success output only — every *error and usage* path still used raw
/// `eprintln!`. The smoke test pipes stdout AND stderr (`2>&1 | head -1`), and
/// the `head` exit races any stderr write: an unguarded `eprintln!` panics
/// ("failed printing to stderr", exit 101), swallowing the real diagnostic and
/// — under the smoke script's `set -e` — killing the run. The intended exit
/// code is applied by the CALLER after this returns — every call site is
/// followed by an explicit `exit`/`return` with its own code — so a broken
/// stderr pipe must NOT exit here at all: exiting 0 on EPIPE would replace
/// the caller's intended 1/2 precisely in the scenario this function was
/// written for (issue #204). A failed write therefore falls through silently
/// and the caller's code stands; further writes on the dead pipe fail the
/// same way. (`print_summary` differs: its callers exit 0 anyway, so exiting
/// 0 on EPIPE there is the intended code.)
fn eprint_line(line: &str) {
    use std::io::Write;
    let mut err = std::io::stderr().lock();
    let _ = writeln!(err, "{line}");
}

/// Write the summary line to stderr, exiting quietly with 0 on a broken pipe.
///
/// The smoke test pipes stdout *and* stderr (`2>&1 | head -1`), so this line
/// races with `head`'s exit: when every result line fit in the pipe buffer,
/// `head` can close the pipe before the summary is written, and an unguarded
/// `eprintln!` panics with "failed printing to stderr" (exit 101). Under the
/// smoke script's `set -e` that kills the whole run with the panic message
/// swallowed by the command capture — the exact silent-101 failure the job
/// has hit intermittently.
fn print_summary(line: &str) {
    use std::io::Write;
    let mut err = std::io::stderr().lock();
    if writeln!(err, "{line}").is_err() {
        std::process::exit(0);
    }
}

fn search(query: &str, json: bool) -> i32 {
    let mut client = match SocketClient::connect_default() {
        Ok(client) => client,
        Err(err) => {
            eprint_line(&format!("cannot connect to the daemon: {err}"));
            eprint_line("is omavrythingd running?");
            return 1;
        }
    };

    // The daemon evicts the index when idle; a query while evicted returns
    // `state: "loading"` and starts a background materialization. Retry briefly
    // so the command returns results instead of a misleading empty page,
    // matching the overlay's reload behavior.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let response = loop {
        let response = match client.search(query, 50, 0) {
            Ok(response) => response,
            Err(err) => {
                eprint_line(&format!("search failed: {err}"));
                return 1;
            }
        };
        if !response.is_loading() || std::time::Instant::now() >= deadline {
            break response;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    };

    if let Some(err) = &response.error {
        if json {
            // Print the full response — the `error` field included — so a
            // --json consumer can read the structured body; the exit code
            // still says failure. Human mode keeps the prose.
            match serde_json::to_string(&response) {
                Ok(text) => print_line(&text),
                Err(_) => eprint_line(&format!("error: {err}")),
            }
        } else {
            eprint_line(&format!("error: {err}"));
        }
        return 1;
    }

    // The retry window elapsed while the index was still materializing
    // (evicted). Printing "0 of 0 result(s)" would present an empty page as a
    // final answer — indistinguishable from "no matches". Say so and fail
    // instead — HUMAN output only: JSON consumers read `state: "loading"`
    // from the body themselves, and refusing to print it would break them.
    if !json && response.is_loading() {
        eprint_line("index is reloading (evicted); try again shortly");
        return 1;
    }

    if json {
        match serde_json::to_string(&response) {
            Ok(text) => print_line(&text),
            Err(err) => {
                eprint_line(&format!("search failed: {err}"));
                return 1;
            }
        }
    } else {
        for item in &response.results {
            print_line(&item.path);
        }
        print_summary(&format!(
            "{} of {} result(s) in {} ms",
            response.results.len(),
            response.total,
            response.took_ms
        ));
    }
    0
}

fn status(json: bool) -> i32 {
    with_runtime(|runtime| {
        runtime.block_on(async {
            let client = match DbusClient::connect().await {
                Ok(client) => client,
                Err(err) => {
                    eprint_line(&format!("cannot connect to the D-Bus interface: {err}"));
                    return 1;
                }
            };
            match client.status().await {
                Ok(status) => {
                    if json {
                        match serde_json::to_string(&status) {
                            Ok(text) => print_line(&text),
                            Err(err) => {
                                eprint_line(&format!("status failed: {err}"));
                                return 1;
                            }
                        }
                    } else {
                        // Memory fields are byte counts that are hard to read
                        // raw (issue #103); the human output adds MiB
                        // counterparts while `--json` keeps the exact bytes so
                        // scripts like benchmark.sh can keep parsing them.
                        let mut keys: Vec<&String> = status.keys().collect();
                        keys.sort();
                        for key in keys {
                            let value = status[key].as_str();
                            if let Some(base) = key.strip_suffix("_bytes") {
                                if let Ok(bytes) = value.parse::<u64>() {
                                    print_line(&format!("{key}: {bytes}"));
                                    print_line(&format!(
                                        "{base}_mib: {:.2}",
                                        bytes as f64 / (1024.0 * 1024.0)
                                    ));
                                    continue;
                                }
                            }
                            print_line(&format!("{key}: {value}"));
                        }
                    }
                    0
                }
                Err(err) => {
                    eprint_line(&format!("status failed: {err}"));
                    1
                }
            }
        })
    })
}

fn rescan(root: Option<&str>) -> i32 {
    with_runtime(|runtime| {
        runtime.block_on(async {
            let client = match DbusClient::connect().await {
                Ok(client) => client,
                Err(err) => {
                    eprint_line(&format!("cannot connect to the D-Bus interface: {err}"));
                    return 1;
                }
            };
            match client.rescan(root.unwrap_or("")).await {
                Ok(added) => {
                    match root {
                        Some(root) => print_line(&format!("{added} entries added under {root}")),
                        None => print_line(&format!("{added} entries added")),
                    }
                    // Traversal failures are recorded in the status, not in
                    // the rescan return value: "N entries added" with silent
                    // read errors would read as a clean success. Point at the
                    // recorded count when it is non-zero.
                    if let Ok(status) = client.status().await {
                        let errors = status
                            .get("scan_errors")
                            .and_then(|v| v.parse::<u64>().ok())
                            .unwrap_or(0);
                        if errors > 0 {
                            print_summary(&format!("{errors} scan error(s); see omavry status"));
                        }
                    }
                    0
                }
                Err(err) => {
                    eprint_line(&format!("rescan failed: {err}"));
                    1
                }
            }
        })
    })
}

fn volumes(json: bool) -> i32 {
    with_runtime(|runtime| {
        runtime.block_on(async {
            let client = match DbusClient::connect().await {
                Ok(client) => client,
                Err(err) => {
                    eprint_line(&format!("cannot connect to the D-Bus interface: {err}"));
                    return 1;
                }
            };
            match client.volumes().await {
                Ok(volumes) => {
                    if json {
                        match serde_json::to_string(&volumes) {
                            Ok(text) => print_line(&text),
                            Err(err) => {
                                eprint_line(&format!("volumes failed: {err}"));
                                return 1;
                            }
                        }
                    } else {
                        for volume in &volumes {
                            let label = volume.get("label").map(String::as_str).unwrap_or("");
                            let fstype = volume.get("fstype").map(String::as_str).unwrap_or("");
                            let status = volume.get("status").map(String::as_str).unwrap_or("");
                            let device = volume.get("device").map(String::as_str).unwrap_or("");
                            let name = if label.is_empty() { device } else { label };
                            print_line(&format!("{name} ({fstype}) {status}"));
                        }
                    }
                    0
                }
                Err(err) => {
                    eprint_line(&format!("volumes failed: {err}"));
                    1
                }
            }
        })
    })
}

fn mount_volume(device: &str) -> i32 {
    with_runtime(|runtime| {
        runtime.block_on(async {
            let client = match DbusClient::connect().await {
                Ok(client) => client,
                Err(err) => {
                    eprint_line(&format!("cannot connect to the D-Bus interface: {err}"));
                    return 1;
                }
            };
            match client.mount_volume(device).await {
                Ok(mount_point) => {
                    print_line(&mount_point);
                    0
                }
                Err(err) => {
                    eprint_line(&format!("mount failed: {err}"));
                    if is_method_timeout(&err) {
                        // The daemon indexes the mounted volume INLINE in
                        // this call; the 600 s client timeout can fire while
                        // that walk is still running. The mount itself
                        // succeeded — only the reply was not seen.
                        eprint_line(
                            "the daemon is still working (the client method timeout \
                             fired); the volume is likely mounted and will be \
                             indexed when the daemon finishes — check 'omavry status'",
                        );
                    }
                    1
                }
            }
        })
    })
}

fn unmount_volume(device: &str) -> i32 {
    with_runtime(|runtime| {
        runtime.block_on(async {
            let client = match DbusClient::connect().await {
                Ok(client) => client,
                Err(err) => {
                    eprint_line(&format!("cannot connect to the D-Bus interface: {err}"));
                    return 1;
                }
            };
            match client.unmount_volume(device).await {
                Ok(()) => 0,
                Err(err) => {
                    eprint_line(&format!("unmount failed: {err}"));
                    1
                }
            }
        })
    })
}

fn mount(uuid: &str) -> i32 {
    with_runtime(|runtime| {
        runtime.block_on(async {
            let client = match DbusClient::connect().await {
                Ok(client) => client,
                Err(err) => {
                    eprint_line(&format!("cannot connect to the D-Bus interface: {err}"));
                    return 1;
                }
            };
            match client.mount_ntfs(uuid).await {
                Ok(mount_point) => {
                    print_line(&mount_point);
                    0
                }
                Err(err) => {
                    eprint_line(&format!("mount failed: {err}"));
                    1
                }
            }
        })
    })
}

fn config_get(json: bool) -> i32 {
    with_runtime(|runtime| {
        runtime.block_on(async {
            let client = match DbusClient::connect().await {
                Ok(client) => client,
                Err(err) => {
                    eprint_line(&format!("cannot connect to the D-Bus interface: {err}"));
                    return 1;
                }
            };
            match client.config().await {
                Ok(map) => {
                    if json {
                        match serde_json::to_string(&map) {
                            Ok(text) => print_line(&text),
                            Err(err) => {
                                eprint_line(&format!("config get failed: {err}"));
                                return 1;
                            }
                        }
                    } else {
                        let mut keys: Vec<&String> = map.keys().collect();
                        keys.sort();
                        for key in keys {
                            print_line(&format!("{key}: {}", map[key]));
                        }
                    }
                    0
                }
                Err(err) => {
                    eprint_line(&format!("config get failed: {err}"));
                    1
                }
            }
        })
    })
}

fn config_set(key: &str, value: &str) -> i32 {
    with_runtime(|runtime| {
        runtime.block_on(async {
            let client = match DbusClient::connect().await {
                Ok(client) => client,
                Err(err) => {
                    eprint_line(&format!("cannot connect to the D-Bus interface: {err}"));
                    return 1;
                }
            };
            match client.set_config(key, value).await {
                Ok(()) => 0,
                Err(err) => {
                    eprint_line(&format!("config set failed: {err}"));
                    1
                }
            }
        })
    })
}

/// Build a current-thread runtime and run `f` on it.
fn with_runtime<F: FnOnce(&tokio::runtime::Runtime) -> i32>(f: F) -> i32 {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            eprint_line(&format!("failed to start runtime: {err}"));
            return 1;
        }
    };
    f(&runtime)
}

fn print_help() {
    print_line(&format!(
        "omavry {VERSION}\n\
         \n\
         Usage: omavry <command> [args]\n\
         \n\
         Commands:\n\
           search [--json] <query>   Search the index (Unix socket)\n\
           status [--json]           Show daemon status (D-Bus)\n\
           rescan [--root <path>]    Rescan all roots or one root (D-Bus, polkit)\n\
           volumes [--json]          List detected volumes and their status (D-Bus)\n\
           mount <uuid>              Mount and index an NTFS partition (D-Bus, polkit)\n\
           mount-volume <device>     Mount and index any volume (D-Bus, polkit)\n\
           unmount-volume <device>   Unmount a volume and drop its index (D-Bus, polkit)\n\
           config get [--json]       Show the daemon configuration (D-Bus)\n\
           config set <key> <val>    Set a configuration value (D-Bus, polkit)\n\
           help                      Show this help\n\
          \n\
          Options:\n\
           -V, --version             Show the version\n\
           -h, --help                Show this help"
    ));
}

/// Format a byte count as MiB with two decimals.
#[cfg(test)]
fn format_mib(bytes: u64) -> String {
    format!("{:.2}", bytes as f64 / (1024.0 * 1024.0))
}

#[cfg(test)]
mod tests {
    use super::format_mib;

    #[test]
    fn formats_mib_with_two_decimals() {
        assert_eq!(format_mib(248_303_253), "236.80");
        assert_eq!(format_mib(0), "0.00");
        assert_eq!(format_mib(1024 * 1024), "1.00");
    }
}

#[cfg(test)]
mod rescan_args_tests {
    use super::parse_rescan_args;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|a| a.to_string()).collect()
    }

    #[test]
    fn no_args_means_all_roots() {
        assert_eq!(parse_rescan_args(&s(&[])), Ok(None));
    }

    #[test]
    fn root_form_both_spellings() {
        assert_eq!(
            parse_rescan_args(&s(&["--root", "/data"])),
            Ok(Some("/data".to_string()))
        );
        assert_eq!(
            parse_rescan_args(&s(&["--root=/data"])),
            Ok(Some("/data".to_string()))
        );
    }

    #[test]
    fn missing_root_value_is_a_usage_error_not_a_full_rescan() {
        // `omavry rescan --root` used to silently rescan EVERYTHING (the
        // daemon's empty root = all roots) with exit 0.
        let err = parse_rescan_args(&s(&["--root"])).unwrap_err();
        assert!(err.contains("--root needs a path"), "{err}");
    }

    #[test]
    fn a_positional_argument_is_a_usage_error_not_a_full_rescan() {
        // `omavry rescan /data` (missing --root) used to silently rescan
        // everything too.
        let err = parse_rescan_args(&s(&["/data"])).unwrap_err();
        assert!(err.contains("unexpected argument"), "{err}");
    }

    #[test]
    fn an_unknown_flag_is_a_usage_error() {
        // `omavry rescan --jso` used to be silently ignored (full rescan).
        assert!(parse_rescan_args(&s(&["--jso"])).is_err());
    }

    #[test]
    fn root_twice_is_a_usage_error() {
        assert!(parse_rescan_args(&s(&["--root=/a", "--root", "/b"])).is_err());
    }

    #[test]
    fn an_empty_root_value_is_a_usage_error_not_a_full_rescan() {
        // The daemon reads an EMPTY root as "all roots": `--root=` (or
        // `--root ''`) must not become the heaviest mutating operation.
        assert!(parse_rescan_args(&s(&["--root="])).is_err());
        assert!(parse_rescan_args(&s(&["--root", ""])).is_err());
    }
}
