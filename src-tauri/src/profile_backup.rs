//! A profile in one file, to keep or to move to another computer: its
//! settings and its whole browser folder (cookies, logins, history, site
//! storage, extensions' data, for every browser it ran in), caches left out.
//! Restoring brings it back with the same id, or as a copy when that id is
//! still here. Personal profiles only; the profile must be closed, since a
//! running browser holds its cookie and login files open.

use crate::space::profile::{self, ProfileMeta, SaveOpts, StoredProfile};
use crate::space::Ticket;
use crate::store;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

/// The backup's own note, first in the archive, so a stray zip is told apart.
const MANIFEST: &str = "octopus-backup.json";
const FORMAT: u32 = 1;

#[derive(Serialize, Deserialize)]
struct Manifest {
    format: u32,
    app: String,
    app_version: String,
    /// Unix seconds.
    created: u64,
    id: String,
    name: String,
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn add_dir<W: Write + std::io::Seek>(
    zip: &mut zip::ZipWriter<W>,
    src: &Path,
    prefix: &str,
    skip: &[PathBuf],
    opts: zip::write::SimpleFileOptions,
) -> Result<()> {
    let Ok(rd) = fs::read_dir(src) else { return Ok(()) };
    for entry in rd.flatten() {
        let path = entry.path();
        if store::is_os_litter(&entry.file_name()) || skip.contains(&path) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        // The browser's single-instance locks name a process that is gone.
        if name.starts_with("Singleton") || name == "lockfile" || name == "parent.lock" {
            continue;
        }
        let child = format!("{prefix}/{name}");
        match entry.file_type() {
            Ok(t) if t.is_dir() => add_dir(zip, &path, &child, skip, opts)?,
            Ok(t) if t.is_file() => {
                let bytes = fs::read(&path).with_context(|| format!("read {}", path.display()))?;
                zip.start_file(&child, opts)?;
                zip.write_all(&bytes)?;
            }
            _ => {}
        }
    }
    Ok(())
}

/// The personal space's ticket: a switch to a team midway is seen through it.
fn personal() -> Result<Ticket> {
    let t = Ticket::now();
    if t.team().is_some() {
        bail!("Backups are for profiles in your own space. Switch to Personal to back up or restore.");
    }
    Ok(t)
}

/// An id that is safe as a folder's name; one in a backup file is anyone's text.
fn plain_id(id: &str) -> bool {
    !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Writes the profile to `dest`; returns the backup's size in bytes.
pub fn backup(id: &str, dest: &Path) -> Result<u64> {
    let here = personal()?;
    if crate::process::Tracker::shared().is_running(id) {
        bail!("Close the profile first: a running browser holds its cookies and logins open.");
    }
    let stored = profile::load_raw(id)?;
    here.still()?;
    if stored.meta.temporary {
        bail!("A temporary profile can't be backed up.");
    }
    let name = stored.config.get("name").and_then(|v| v.as_str()).unwrap_or("(unnamed)").to_string();
    let udd = store::user_data_root()?.join(id);

    // Written beside the target first, so a failed backup never leaves half a file under its name.
    let partial = dest.with_extension("partial");
    let file = fs::File::create(&partial).with_context(|| format!("create {}", partial.display()))?;
    let mut zip = zip::ZipWriter::new(file);
    let opts = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .large_file(true);
    let written = (|| -> Result<()> {
        let manifest = Manifest {
            format: FORMAT,
            app: "Octopus Agent".into(),
            app_version: env!("CARGO_PKG_VERSION").into(),
            created: now(),
            id: id.to_string(),
            name: name.clone(),
        };
        zip.start_file(MANIFEST, opts)?;
        zip.write_all(serde_json::to_string_pretty(&manifest)?.as_bytes())?;
        zip.start_file("profile.json", opts)?;
        zip.write_all(serde_json::to_string_pretty(&stored)?.as_bytes())?;
        if udd.is_dir() {
            add_dir(&mut zip, &udd, "user-data", &crate::profile_cache::cache_dirs(&udd), opts)?;
        }
        zip.finish()?;
        Ok(())
    })();
    if let Err(e) = written {
        let _ = fs::remove_file(&partial);
        return Err(e);
    }
    let _ = fs::remove_file(dest);
    fs::rename(&partial, dest).with_context(|| format!("write {}", dest.display()))?;
    Ok(fs::metadata(dest).map(|m| m.len()).unwrap_or(0))
}

/// Brings a backup back: under its own id when that is free and plain, else as a copy
/// with a new id and "(restored)" after its name.
pub fn restore(src: &Path) -> Result<ProfileMeta> {
    let here = personal()?;
    let file = fs::File::open(src).with_context(|| format!("open {}", src.display()))?;
    let mut zip = zip::ZipArchive::new(file).context("This file is not an Octopus Agent profile backup.")?;
    let manifest: Manifest = {
        let mut f = zip.by_name(MANIFEST).context("This file is not an Octopus Agent profile backup.")?;
        let mut s = String::new();
        f.read_to_string(&mut s)?;
        serde_json::from_str(&s).context("This backup's description can't be read.")?
    };
    if manifest.format > FORMAT {
        bail!("This backup was made by a newer Octopus Agent ({}). Update this one to restore it.", manifest.app_version);
    }
    let mut stored: StoredProfile = {
        let mut f = zip.by_name("profile.json").context("This backup holds no profile.")?;
        let mut s = String::new();
        f.read_to_string(&mut s)?;
        serde_json::from_str(&s).context("This backup's profile can't be read.")?
    };

    let taken = !plain_id(&stored.meta.id) || profile::in_active_space(&stored.meta.id);
    // Judged in a team, an id of the person's own would read as free and its folder be cleared below.
    here.still()?;
    if taken {
        stored.meta.id = uuid::Uuid::new_v4().to_string();
        let name = stored.config.get("name").and_then(|v| v.as_str()).unwrap_or("(unnamed)").to_string();
        stored.config.insert("name".into(), serde_json::Value::String(format!("{name} (restored)")));
    }
    stored.meta.pinned = false;
    stored.meta.temporary = false;
    let id = stored.meta.id.clone();
    let udd = store::user_data_root()?.join(&id);
    if udd.exists() {
        fs::remove_dir_all(&udd).with_context(|| format!("clear {}", udd.display()))?;
    }

    let unpacked = (|| -> Result<()> {
        for i in 0..zip.len() {
            let mut f = zip.by_index(i)?;
            if f.is_dir() {
                continue;
            }
            let Some(rel) = f.enclosed_name() else { continue };
            let rel = rel.to_string_lossy().replace('\\', "/");
            let Some(sub) = rel.strip_prefix("user-data/") else { continue };
            let out = udd.join(sub);
            if let Some(parent) = out.parent() {
                fs::create_dir_all(parent)?;
            }
            let mut w = fs::File::create(&out).with_context(|| format!("write {}", out.display()))?;
            std::io::copy(&mut f, &mut w)?;
        }
        Ok(())
    })();
    if let Err(e) = unpacked {
        let _ = fs::remove_dir_all(&udd);
        return Err(e);
    }
    match profile::save_here(stored, SaveOpts::default()) {
        Ok(row) => Ok(row),
        Err(e) => {
            let _ = fs::remove_dir_all(&udd);
            Err(e)
        }
    }
}

/// Backs the profile up to the file the person chose.
#[tauri::command]
pub async fn profile_backup(id: String, path: String) -> Result<u64, String> {
    tokio::task::spawn_blocking(move || backup(&id, Path::new(&path)))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{e:#}"))
}

/// Restores a profile from a backup file; returns its row.
#[tauri::command]
pub async fn profile_restore(path: String) -> Result<ProfileMeta, String> {
    tokio::task::spawn_blocking(move || restore(Path::new(&path)))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{e:#}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(path: &Path, body: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }

    fn put_profile(id: &str) {
        let body = serde_json::json!({ "name": "Mine", "_meta": { "id": id } });
        put(&store::profiles_dir().unwrap().join(format!("{id}.json")), &body.to_string());
        put(&store::user_data_root().unwrap().join(id).join("Default/Cookies"), "cookies");
    }

    /// A backup file whose profile calls itself `id`.
    fn backup_file(at: &Path, id: &str) {
        let mut zip = zip::ZipWriter::new(fs::File::create(at).unwrap());
        let opts = zip::write::SimpleFileOptions::default();
        let note = Manifest { format: FORMAT, app: "x".into(), app_version: "1".into(), created: 0, id: id.into(), name: "x".into() };
        let profile = serde_json::json!({ "name": "x", "_meta": { "id": id } });
        for (name, body) in [
            (MANIFEST, serde_json::to_string(&note).unwrap()),
            ("profile.json", profile.to_string()),
            ("user-data/Default/Cookies", "restored".into()),
        ] {
            zip.start_file(name, opts).unwrap();
            zip.write_all(body.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
    }

    #[test]
    fn a_backup_comes_back_under_its_id_or_as_a_copy() {
        let root = store::test_root("backup-round").with_config();
        put_profile("p1");
        let file = root.path.join("p1.zip");
        assert!(backup("p1", &file).unwrap() > 0);
        let copy = restore(&file).unwrap();
        assert_ne!(copy.id, "p1");
        assert_eq!(copy.name, "Mine (restored)");

        fs::remove_file(store::profiles_dir().unwrap().join("p1.json")).unwrap();
        assert_eq!(restore(&file).unwrap().id, "p1");
        let cookies = store::user_data_root().unwrap().join("p1/Default/Cookies");
        assert_eq!(fs::read_to_string(cookies).unwrap(), "cookies");
    }

    /// The id in a backup names the folder that is cleared first: it must not walk out.
    #[test]
    fn an_id_that_is_a_path_clears_no_folder() {
        let root = store::test_root("backup-walk").with_config();
        put_profile("p1");
        let keep = root.path.join("keep/f");
        put(&keep, "mine");
        let file = root.path.join("bad.zip");
        for id in ["../keep", "..", ".", "p1/Default", "C:keep", keep.parent().unwrap().to_str().unwrap()] {
            backup_file(&file, id);
            assert!(plain_id(&restore(&file).unwrap().id), "{id}");
            assert!(keep.is_file(), "{id} cleared a folder outside user-data");
            assert!(store::user_data_root().unwrap().join("p1/Default/Cookies").is_file(), "{id} cleared p1");
        }
    }

    #[test]
    fn a_team_space_has_neither() {
        let root = store::test_root("backup-team").with_config();
        put_profile("p1");
        let file = root.path.join("p1.zip");
        backup_file(&file, "p1");
        let team = serde_json::json!({
            "space": { "kind": "team", "team_id": "t1" },
            "teams": [{ "id": "t1", "name": "T", "server": "http://127.0.0.1:9" }],
        });
        put(&store::local_root().unwrap().join("teams.json"), &team.to_string());
        crate::team::drop_cache();
        assert_eq!(crate::team::active_team().as_deref(), Some("t1"));
        let out = root.path.join("out.zip");
        assert!(backup("p1", &out).unwrap_err().to_string().contains("your own space"));
        assert!(!out.exists());
        assert!(restore(&file).unwrap_err().to_string().contains("your own space"));
        assert!(store::user_data_root().unwrap().join("p1/Default/Cookies").is_file());
    }
}
