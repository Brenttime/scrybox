use std::ffi::OsString;

use scrybox_server::Config;

struct RestoreEnv(&'static str, Option<OsString>);

impl Drop for RestoreEnv {
    fn drop(&mut self) {
        if let Some(value) = self.1.take() {
            std::env::set_var(self.0, value);
        } else {
            std::env::remove_var(self.0);
        }
    }
}

#[test]
fn defaults_to_standalone_without_route_kill_switch() {
    let node_upstream = RestoreEnv(
        "SCRYBOX_NODE_UPSTREAM",
        std::env::var_os("SCRYBOX_NODE_UPSTREAM"),
    );
    let rust_routes = RestoreEnv("RUST_ROUTES", std::env::var_os("RUST_ROUTES"));
    std::env::remove_var("SCRYBOX_NODE_UPSTREAM");
    std::env::set_var("RUST_ROUTES", "not-a-route");

    let cfg = Config::from_env().unwrap();

    assert!(cfg.node_upstream.is_empty());
    assert!(cfg.rust_routes.is_empty());
    drop((node_upstream, rust_routes));
}
