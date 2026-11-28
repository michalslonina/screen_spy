use clap::Parser;

fn main() {
    let cli = screen_spy_cli::cli::Cli::parse();
    if let Err(err) = screen_spy_cli::run(cli) {
        eprintln!("screen-spy: {err:#}");
        std::process::exit(1);
    }
}
