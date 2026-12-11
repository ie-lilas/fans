#[cfg(not(target_os = "macos"))]
compile_error!("fans requires macOS and Apple's IOKit framework");

#[cfg(target_os = "macos")]
mod fan;
#[cfg(target_os = "macos")]
mod smc;

#[cfg(target_os = "macos")]
mod cli;

#[cfg(target_os = "macos")]
fn main() -> std::process::ExitCode {
    cli::main()
}
