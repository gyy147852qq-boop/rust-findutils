use std::ffi::OsString;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let code = rust_findutils::find::run_os(args);
    ExitCode::from(code as u8)
}
