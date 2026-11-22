use std::{env, fs, io::Write, path::Path};

use flate2::{write::GzEncoder, Compression};

fn escape_rust_string(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

fn main() {
    let out_dir = env::var("OUT_DIR").expect("OUT_DIR");
    let config_path = Path::new("..").join("cache").join("station_config.json");

    let mut networks: Vec<(String, String)> = Vec::new();
    if config_path.exists() {
        if let Ok(text) = fs::read_to_string(&config_path) {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
                if let Some(arr) = value.get("wifi_networks").and_then(|v| v.as_array()) {
                    for item in arr {
                        let ssid = item
                            .get("ssid")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_owned();
                        let pass = item
                            .get("password")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_owned();
                        if !ssid.is_empty() {
                            networks.push((ssid, pass));
                        }
                    }
                }
            }
        }
    }

    // Сети и пароли берутся только из `cache/station_config.json`
    // (gitignored). В репозитории секретов нет: при отсутствии конфигурации
    // список сетей остаётся пустым.

    let mut content = String::from("pub const WIFI_NETWORKS: &[(&str, &str)] = &[\n");
    for (ssid, pass) in &networks {
        content.push_str(&format!(
            "    (\"{}\", \"{}\"),\n",
            escape_rust_string(ssid),
            escape_rust_string(pass)
        ));
    }
    content.push_str("];\n");

    let dest = Path::new(&out_dir).join("wifi_networks.rs");
    fs::write(&dest, content).expect("write wifi_networks.rs");

    let page_path = Path::new("src").join("config_page.html");
    let page = fs::read(&page_path).expect("read config_page.html");
    let mut encoder = GzEncoder::new(Vec::new(), Compression::best());
    encoder.write_all(&page).expect("gzip config_page.html");
    let compressed = encoder.finish().expect("finish gzip config_page.html");
    let gz_dest = Path::new(&out_dir).join("config_page.html.gz");
    fs::write(&gz_dest, compressed).expect("write config_page.html.gz");

    println!("cargo:rerun-if-changed=../cache/station_config.json");
    println!("cargo:rerun-if-changed=src/config_page.html");
}
