use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let code = rust_findutils::xargs::run_os(args);
    ExitCode::from(code as u8)
}
