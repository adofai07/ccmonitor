fn main() {
    let env = ccquota::paths::Env::from_process();
    let args = std::env::args().skip(1).collect();
    std::process::exit(ccquota::cli::run(env, args));
}
