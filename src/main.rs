use clap::Parser;
fn main() {
    match rust_performance_lens::cli::execute(rust_performance_lens::cli::Cli::parse()) {
        Ok(code) => std::process::exit(code),
        Err(error) => {
            eprintln!("rplens: {error:#}");
            let refused = error.is::<rust_performance_lens::machine::Refused>();
            std::process::exit(if refused { 4 } else { 1 });
        }
    }
}
