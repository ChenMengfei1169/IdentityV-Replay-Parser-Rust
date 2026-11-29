//! Binary entry point for the Identity V replay CLI.

#[cfg(feature = "mimalloc-allocator")]
#[global_allocator]
static GLOBAL_ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() {
    let arguments = idv::cli::process_arguments();
    let code = idv::cli::run(&arguments);
    std::process::exit(code);
}
