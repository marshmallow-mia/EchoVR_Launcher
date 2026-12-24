//! Pure-Rust Ed25519 plugin key generator, signer, and SFTP dev-folder packager.
//!
//! Uses the exact PKCS#8 PEM private key format and `echovr-plugin-v1` statement format
//! verified by `src/core/signing.rs` and `scripts/sign.py`, with no OpenSSL dependency.
//!
//! Usage:
//!   cargo run --example sign_plugin -- keygen <key.pem>
//!   cargo run --example sign_plugin -- pubkey <key.pem>
//!   cargo run --example sign_plugin -- plugin <folder> --key <key.pem> [--zip <out.zip>] [--sftp-dir <dir>]

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use base64::Engine;
use ed25519_dalek::{Signer, SigningKey};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const STATEMENT: &str = "echovr-plugin-v1";
const SIG_FILE: &str = "plugin.sig";
/// PKCS#8 v1 DER header for an Ed25519 private key (RFC 8410) followed by 32-byte seed.
const PKCS8_PREFIX: [u8; 16] = [
    0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20,
];

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn write_pem(path: &Path, seed: &[u8; 32]) -> Result<()> {
    let mut der = Vec::with_capacity(48);
    der.extend_from_slice(&PKCS8_PREFIX);
    der.extend_from_slice(seed);
    let b64 = base64::engine::general_purpose::STANDARD.encode(&der);
    let pem = format!("-----BEGIN PRIVATE KEY-----\n{b64}\n-----END PRIVATE KEY-----\n");
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, pem)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

fn read_signing_key(path: &Path) -> Result<SigningKey> {
    let text = fs::read_to_string(path).with_context(|| format!("read key {}", path.display()))?;
    let body: String = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("-----"))
        .collect();
    let der = base64::engine::general_purpose::STANDARD
        .decode(&body)
        .context("decode PEM base64")?;
    if der.len() < 32 {
        bail!("key DER too short");
    }
    let seed: [u8; 32] = der[der.len() - 32..].try_into().expect("32 bytes");
    Ok(SigningKey::from_bytes(&seed))
}

fn format_pubkey_rust(pk: &[u8; 32]) -> String {
    let mut out = String::from("[\n");
    for chunk in pk.chunks(16) {
        out.push_str("    ");
        for (i, b) in chunk.iter().enumerate() {
            if i > 0 {
                out.push(' ');
            }
            out.push_str(&format!("0x{b:02x},"));
        }
        out.push('\n');
    }
    out.push(']');
    out
}

fn collect_files(root: &Path, cur: &Path, out: &mut BTreeMap<String, String>) -> Result<()> {
    for entry in fs::read_dir(cur)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            collect_files(root, &path, out)?;
        } else {
            let rel = path
                .strip_prefix(root)?
                .to_string_lossy()
                .replace('\\', "/");
            if rel == SIG_FILE {
                continue;
            }
            if rel.contains('\n') || rel.contains("  ") {
                bail!("cannot sign file named {rel:?}");
            }
            out.insert(rel, sha256_hex(&fs::read(&path)?));
        }
    }
    Ok(())
}

fn cmd_keygen(key_path: &Path) -> Result<()> {
    let mut seed = [0u8; 32];
    rand::fill(&mut seed);
    let sk = SigningKey::from_bytes(&seed);
    let pk = sk.verifying_key().to_bytes();
    write_pem(key_path, &seed)?;
    println!("Wrote private key: {}", key_path.display());
    println!("Key ID: {}", &sha256_hex(&pk)[..16]);
    println!("Public key bytes for src/core/signing.rs PLUGIN_KEYS:");
    println!("{}", format_pubkey_rust(&pk));
    Ok(())
}

fn cmd_pubkey(key_path: &Path) -> Result<()> {
    let sk = read_signing_key(key_path)?;
    let pk = sk.verifying_key().to_bytes();
    println!("Key ID: {}", &sha256_hex(&pk)[..16]);
    println!("{}", format_pubkey_rust(&pk));
    Ok(())
}

fn cmd_plugin(
    folder: &Path,
    key_path: &Path,
    zip_out: Option<&Path>,
    sftp_dir: Option<&Path>,
) -> Result<()> {
    let sk = read_signing_key(key_path)?;
    let pk = sk.verifying_key().to_bytes();
    let key_id = sha256_hex(&pk)[..16].to_string();

    let desc_text = fs::read_to_string(folder.join("plugin.json"))
        .context("read plugin.json in plugin folder")?;
    let desc: Value = serde_json::from_str(&desc_text).context("parse plugin.json")?;
    let id = desc["id"].as_str().unwrap_or("").to_string();
    let name = desc["name"].as_str().unwrap_or("").to_string();
    let summary = desc["summary"].as_str().unwrap_or("").to_string();
    let description = desc["description"].as_str().unwrap_or("").to_string();
    let author = desc["author"].as_str().unwrap_or("").to_string();
    let version = desc["version"].as_str().unwrap_or("").to_string();
    let icon = desc["icon"].as_str().unwrap_or("plugin").to_string();
    if id.is_empty() || version.is_empty() {
        bail!("plugin.json needs id and version");
    }

    let mut files = BTreeMap::new();
    collect_files(folder, folder, &mut files)?;

    let mut statement = format!("{STATEMENT}\nid {id}\nversion {version}\n");
    for (rel, sha) in &files {
        statement.push_str(&format!("{sha}  {rel}\n"));
    }

    let sig = sk.sign(statement.as_bytes());
    let sig_json = json!({
        "schema": 1,
        "statement": statement,
        "signatures": [{
            "key": key_id,
            "sha256": sha256_hex(statement.as_bytes()),
            "sig": base64::engine::general_purpose::STANDARD.encode(sig.to_bytes()),
        }],
    });
    fs::write(
        folder.join(SIG_FILE),
        format!("{}\n", serde_json::to_string_pretty(&sig_json)?),
    )?;
    println!(
        "Signed {id} {version}: {} files (key {key_id})",
        files.len()
    );

    let make_zip = |out_path: &Path| -> Result<(usize, String)> {
        if let Some(p) = out_path.parent() {
            fs::create_dir_all(p)?;
        }
        let f = fs::File::create(out_path)?;
        let mut z = zip::ZipWriter::new(f);
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        let mut all_paths: Vec<String> = files.keys().cloned().collect();
        all_paths.push(SIG_FILE.to_string());
        all_paths.sort();
        for rel in &all_paths {
            z.start_file(rel, opts)?;
            z.write_all(&fs::read(folder.join(rel))?)?;
        }
        z.finish()?;
        let data = fs::read(out_path)?;
        let sha = sha256_hex(&data);
        println!("{}: {} bytes, sha256 {sha}", out_path.display(), data.len());
        Ok((data.len(), sha))
    };

    if let Some(z) = zip_out {
        make_zip(z)?;
    }

    if let Some(sftp) = sftp_dir {
        let zip_name = format!("{id}-{version}.zip");
        let zip_path = sftp.join("files").join(&zip_name);
        let (size, sha) = make_zip(&zip_path)?;
        let mut entry = json!({
            "id": id,
            "name": name,
            "summary": summary,
            "author": author,
            "version": version,
            "url": format!("files/{zip_name}"),
            "sha256": sha,
            "homepage": "https://github.com/echo-vrce/Echo-RS",
            "icon": icon,
            "size": size,
        });
        if !description.is_empty() {
            entry["description"] = Value::String(description);
        }
        let catalog = json!({
            "schema": 1,
            "plugins": [entry],
        });
        fs::write(
            sftp.join("plugins.json"),
            format!("{}\n", serde_json::to_string_pretty(&catalog)?),
        )?;
        println!(
            "Wrote SFTP dev folder catalogue: {}",
            sftp.join("plugins.json").display()
        );
    }

    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("keygen") => {
            let path = PathBuf::from(args.get(1).context("missing key path")?);
            cmd_keygen(&path)
        }
        Some("pubkey") => {
            let path = PathBuf::from(args.get(1).context("missing key path")?);
            cmd_pubkey(&path)
        }
        Some("plugin") => {
            let folder = PathBuf::from(args.get(1).context("missing plugin folder")?);
            let mut key: Option<PathBuf> = None;
            let mut zip: Option<PathBuf> = None;
            let mut sftp: Option<PathBuf> = None;
            let mut i = 2;
            while i < args.len() {
                match args[i].as_str() {
                    "--key" => {
                        key = Some(PathBuf::from(
                            args.get(i + 1).context("missing --key value")?,
                        ));
                        i += 2;
                    }
                    "--zip" => {
                        zip = Some(PathBuf::from(
                            args.get(i + 1).context("missing --zip value")?,
                        ));
                        i += 2;
                    }
                    "--sftp-dir" => {
                        sftp = Some(PathBuf::from(
                            args.get(i + 1).context("missing --sftp-dir value")?,
                        ));
                        i += 2;
                    }
                    other => bail!("unknown flag {other}"),
                }
            }
            let key = key.context("missing --key <path>")?;
            cmd_plugin(&folder, &key, zip.as_deref(), sftp.as_deref())
        }
        _ => bail!("usage: sign_plugin <keygen|pubkey|plugin> ..."),
    }
}
