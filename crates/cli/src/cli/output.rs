/*
 * Output formatting, terminal helpers, and quickstart guide.
 * Owned by: crates/cli
 */

/// Output representation mode requested by caller flags.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum OutputFormat {
    Table,
    Json,
    Jsonl,
}

/// Helper to format data according to requested output format.
/// Returns serialized String for Json/Jsonl or None if Table format is active.
pub fn format_output<T: serde::Serialize>(
    format: OutputFormat,
    data: &T,
) -> Result<Option<String>, serde_json::Error> {
    match format {
        OutputFormat::Json => Ok(Some(serde_json::to_string_pretty(data)?)),
        OutputFormat::Jsonl => Ok(Some(serde_json::to_string(data)?)),
        OutputFormat::Table => Ok(None),
    }
}

/// Helper to print output according to requested format.
/// For Json and Jsonl, prints the serialized payload.
/// For Table, executes the provided render closure.
pub fn render_output<T: serde::Serialize>(
    format: OutputFormat,
    data: &T,
    table_fn: impl FnOnce(&T),
) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(formatted) = format_output(format, data)? {
        println!("{}", formatted);
    } else {
        table_fn(data);
    }
    Ok(())
}

/// Resets Windows console mode to standard interactive settings (line input + echo input + processed input)
/// to ensure any previous abnormal termination or raw terminal mode leaves console input working normally.
#[cfg(windows)]
pub fn reset_windows_console_mode() {
    unsafe {
        #[link(name = "kernel32")]
        extern "system" {
            fn GetStdHandle(nStdHandle: u32) -> *mut std::ffi::c_void;
            fn GetConsoleMode(hConsoleHandle: *mut std::ffi::c_void, lpMode: *mut u32) -> i32;
            fn SetConsoleMode(hConsoleHandle: *mut std::ffi::c_void, dwMode: u32) -> i32;
        }
        const STD_INPUT_HANDLE: u32 = -10i32 as u32;
        const ENABLE_PROCESSED_INPUT: u32 = 0x0001;
        const ENABLE_LINE_INPUT: u32 = 0x0002;
        const ENABLE_ECHO_INPUT: u32 = 0x0004;
        const ENABLE_EXTENDED_FLAGS: u32 = 0x0080;
        const ENABLE_QUICK_EDIT_MODE: u32 = 0x0040;

        let handle = GetStdHandle(STD_INPUT_HANDLE);
        if !handle.is_null() && handle != (-1isize as *mut std::ffi::c_void) {
            let mut mode = 0u32;
            if GetConsoleMode(handle, &mut mode) != 0 {
                let new_mode = mode
                    | ENABLE_PROCESSED_INPUT
                    | ENABLE_LINE_INPUT
                    | ENABLE_ECHO_INPUT
                    | ENABLE_EXTENDED_FLAGS
                    | ENABLE_QUICK_EDIT_MODE;
                let _ = SetConsoleMode(handle, new_mode);
            }
        }
    }
}

#[cfg(not(windows))]
pub fn reset_windows_console_mode() {}

/// Reads a password or secret input securely, falling back to standard input
/// when running in non-interactive, piped, or pseudo-terminal environments where /dev/tty is absent.
pub fn read_secret_input() -> Result<String, Box<dyn std::error::Error>> {
    let res = match rpassword::read_password() {
        Ok(pass) => Ok(pass),
        Err(_) => {
            let mut line = String::new();
            std::io::stdin().read_line(&mut line)?;
            Ok(line.trim_end_matches(['\r', '\n']).to_string())
        }
    };
    reset_windows_console_mode();
    res
}

/// Prints the interactive quickstart banner and guided workflow overview for bare terminal execution.
pub fn print_quickstart_guide() {
    println!(
        "Axiom API Gateway & Data Access Platform (v{})",
        env!("CARGO_PKG_VERSION")
    );
    println!(
        "High-performance multi-dialect gateway, embedded metadata, and native blob storage.\n"
    );
    println!("QUICKSTART WORKFLOWS:");
    println!(
        "  1. Start Gateway:       axiom server          (Launch daemon on http://127.0.0.1:4500)"
    );
    println!(
        "  2. Web UI Setup:        http://127.0.0.1:4500/system  (First-run setup wizard & dashboard)"
    );
    println!(
        "  3. Super Admin CLI:     axiom user show       (Inspect root super admin or reset credentials)"
    );
    println!(
        "  4. Check Diagnostics:   axiom doctor          (Validate environment, ports & database connectivity)"
    );
    println!(
        "  5. Inspect State:       axiom status          (View live gateway health and cluster state)\n"
    );
    println!("PRIMARY COMMANDS:");
    println!(
        "  axiom db [ls|add|test|rm]     Upstream database connections, pooling & reachability"
    );
    println!(
        "  axiom blob [stats|scrub|ns]   Native blob storage, telemetry, scrubbing & namespaces"
    );
    println!(
        "  axiom user [show|update]      Super Admin recovery & credentials (direct host metadata DB)"
    );
    println!("  axiom key [ls|create|rotate]  Machine API keys, rate limits, and tokens");
    println!("  axiom role [ls|create|update] RBAC permissions and role assignments\n");
    println!("Run 'axiom --help' for the complete command reference, flags, and options.");
}
