use std::{env, fs, path::Path};

fn escape_rust_string(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

fn main() {
    let out_dir = env::var("OUT_DIR").expect("OUT_DIR");
    let config_path = Path::new("..").join("cache").join("station_config.json");

    let mut networks: Vec<(String, String)> = Vec::new();
    let mut mic_gain_db: f32 = 0.0;
    if config_path.exists() {
        if let Ok(text) = fs::read_to_string(&config_path) {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
                mic_gain_db = value
                    .get("mic_gain_db")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0) as f32;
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

    // Если файла нет или в нём нет сетей — используем пары по умолчанию,
    // чтобы прошивка могла подключиться сразу после первой сборки.
    if networks.is_empty() {
        networks.push(("RT-335-2.4GHz".to_owned(), "13102019".to_owned()));
        networks.push(("YOTA-7931".to_owned(), "55EC2157".to_owned()));
    }

    let mut content = String::from("pub const WIFI_NETWORKS: &[(&str, &str)] = &[\n");
    for (ssid, pass) in &networks {
        content.push_str(&format!(
            "    (\"{}\", \"{}\"),\n",
            escape_rust_string(ssid),
            escape_rust_string(pass)
        ));
    }
    content.push_str("];\n");
    content.push_str(&format!(
        "pub const MIC_GAIN_DB: f32 = {:.1};\n",
        mic_gain_db
    ));

    let dest = Path::new(&out_dir).join("wifi_networks.rs");
    fs::write(&dest, content).expect("write wifi_networks.rs");

    println!("cargo:rerun-if-changed=../cache/station_config.json");
    println!("cargo:rerun-if-changed=../core_logic/src/kws.rs");
}
