//! Emit the OpenAPI 3.1 contract for one Awaken API surface to stdout:
//! - default / `--surface=console-admin`: `contracts/openapi.generated.json`
//! - `--surface=app-backend`: `contracts/openapi.app-backend.generated.json`
//! - `--surface=browser-client`: `contracts/openapi.browser-client.generated.json`
//!
//! ```sh
//! cargo run -p awaken-admin-config-api --features schema --example export_openapi -- --surface=app-backend
//! ```

fn main() {
    let surface = std::env::args()
        .skip(1)
        .find_map(|arg| arg.strip_prefix("--surface=").map(str::to_owned))
        .unwrap_or_else(|| "console-admin".to_string());
    let doc = match surface.as_str() {
        "console-admin" => awaken_admin_config_api::openapi::openapi_document(),
        "app-backend" => awaken_admin_config_api::app_openapi::app_backend_openapi_document(),
        "browser-client" => awaken_admin_config_api::app_openapi::browser_client_openapi_document(),
        other => {
            eprintln!(
                "unknown --surface={other}; expected console-admin, app-backend, or browser-client"
            );
            std::process::exit(2);
        }
    };
    println!(
        "{}",
        serde_json::to_string_pretty(&doc).expect("document serializes")
    );
}
