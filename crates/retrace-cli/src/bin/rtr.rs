fn main() -> anyhow::Result<()> {
    let code = retrace_cli::run()?;
    if code != 0 {
        std::process::exit(code);
    }
    Ok(())
}
