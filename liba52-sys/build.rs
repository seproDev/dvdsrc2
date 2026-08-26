use pkg_config::Config;

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    if Config::new().probe("liba52").is_err() {
        println!("cargo::rustc-link-lib=a52");
    }
}
