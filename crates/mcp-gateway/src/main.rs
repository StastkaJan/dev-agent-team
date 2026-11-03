#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // umask 077 before anything is written: audit and oauth files are owner-only (spec §4.2)
    unsafe { libc_umask(0o077) };
    // Worker modes hold no policy: no config, grants, OAuth or audit is loaded (run host spec §6.2).
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("forward") => return dat_mcp::forward::main_forward(&args[2..]).await,
        Some("probe") => return dat_mcp::forward::main_probe(&args[2..]).await,
        _ => {}
    }
    let p = |var: &str, def: &str| std::path::PathBuf::from(std::env::var(var).unwrap_or_else(|_| def.into()));
    let state = dat_mcp::state::State::load(p("DAT_MCP_ETC", "/etc/dat-mcp"), p("DAT_MCP_GRANTS", "/grants"),
        p("DAT_MCP_OAUTH", "/oauth"), p("DAT_MCP_AUDIT", "/audit"))?;
    eprintln!("dat-mcp: agent :8080, host :8781");
    dat_mcp::serve(state, "0.0.0.0:8080".parse()?, "0.0.0.0:8781".parse()?).await
}

extern "C" {
    #[link_name = "umask"]
    fn libc_umask(mask: u32) -> u32;
}
