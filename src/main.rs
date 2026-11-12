use clap::Parser;
fn main() {
    match rust_performance_lens::cli::execute(rust_performance_lens::cli::Cli::parse()) {
        Ok(code) => std::process::exit(code),
        Err(error) => {
            eprintln!("rplens: {error:#}");
            std::process::exit(1);
        }
    }
}
