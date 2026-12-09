//! `inkbridge-host`: the host on the command line (see [`ib_host::cli`]).

fn main() -> std::process::ExitCode {
    ib_host::cli::main(false)
}
