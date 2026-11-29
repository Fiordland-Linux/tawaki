use crate::{flatpak, fsx};
use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const MAX_INDEX: u64 = 128 << 20;

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct App {
    pub id: String,
    pub name: String,
    pub summary: String,
    pub version: String,
    pub remote: String,
    pub verified: bool,
}

#[derive(Serialize, Deserialize, Default)]
struct Index {
    key: Vec<String>,
    apps: Vec<App>,
}

fn roots() -> Vec<PathBuf> {
    let mut r = vec![];
    if let Some(d) = dirs::data_dir() {
        r.push(d.join("flatpak"));
    }
    r.push(PathBuf::from("/var/lib/flatpak"));
    r
}

fn sources() -> Vec<(String, PathBuf, String)> {
    let arch = std::env::consts::ARCH;
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = vec![];
    for root in roots() {
        let Ok(remotes) = std::fs::read_dir(root.join("appstream")) else {
            continue;
        };
        for remote in remotes.flatten() {
            let name = remote.file_name().to_string_lossy().into_owned();
            let active = remote.path().join(arch).join("active");
            let xml = active.join("appstream.xml");
            if !flatpak::valid_remote(&name) || !xml.is_file() || seen.contains(&name) {
                continue;
            }
            let commit = std::fs::canonicalize(&active)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            seen.insert(name.clone());
            out.push((name, xml, commit));
        }
    }
    out.sort();
    out
}

fn cache_path() -> Option<PathBuf> {
    fsx::cache_root().ok().map(|d| d.join("flatpak-index.json"))
}

pub fn sane(a: &App) -> bool {
    flatpak::valid_id(&a.id) && flatpak::valid_remote(&a.remote)
}

pub fn installed_ids() -> HashSet<String> {
    roots()
        .into_iter()
        .filter_map(|r| std::fs::read_dir(r.join("app")).ok())
        .flat_map(|d| d.flatten())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect()
}

fn read_index(path: &Path) -> Option<Index> {
    serde_json::from_slice(&fsx::read_limited(path, MAX_INDEX)?).ok()
}

pub fn load() -> &'static [App] {
    static APPS: OnceLock<Vec<App>> = OnceLock::new();
    APPS.get_or_init(|| build_from(&sources(), cache_path().as_deref()))
}

pub fn has_catalogue() -> bool {
    !sources().is_empty()
}

fn build_from(srcs: &[(String, PathBuf, String)], path: Option<&Path>) -> Vec<App> {
    let key: Vec<String> = srcs.iter().map(|(n, _, c)| format!("{n}={c}")).collect();
    let old = path.and_then(read_index);
    if let Some(idx) = old.as_ref().filter(|i| i.key == key) {
        return idx.apps.iter().filter(|a| sane(a)).cloned().collect();
    }
    let parsed = std::thread::scope(|s| {
        let hs: Vec<_> = srcs
            .iter()
            .map(|(name, xml, _)| s.spawn(move || parse(xml, name)))
            .collect();
        hs.into_iter()
            .map(|h| h.join().ok().flatten())
            .collect::<Vec<_>>()
    });
    let mut apps = vec![];
    let mut failed = vec![];
    for ((name, _, _), got) in srcs.iter().zip(parsed) {
        match got {
            Some(list) => apps.extend(list),
            None => {
                failed.push(name.as_str());
                let kept = old.iter().flat_map(|i| &i.apps);
                apps.extend(kept.filter(|a| a.remote == *name).cloned());
            }
        }
    }
    apps.retain(sane);
    if !failed.is_empty() {
        eprintln!(
            "  couldn't read the Flatpak catalogue for {}, using the last complete copy. Refresh AppStream and retry.",
            failed.join(", ")
        );
        return apps;
    }
    let idx = Index { key, apps };
    if let (Some(p), Ok(bytes)) = (path, serde_json::to_vec(&idx)) {
        let _ = fsx::write_atomic(p, &bytes);
    }
    idx.apps
}

fn has_lang(e: &BytesStart) -> bool {
    e.try_get_attribute("xml:lang").ok().flatten().is_some()
}

fn attr(e: &BytesStart, key: &str) -> Option<String> {
    e.try_get_attribute(key).ok().flatten().and_then(|a| {
        a.decoded_and_normalized_value(quick_xml::XmlVersion::Implicit1_0, e.decoder())
            .ok()
            .map(|v| v.into_owned())
    })
}

#[derive(PartialEq)]
enum Field {
    None,
    Id,
    Name,
    Summary,
    Verified,
    Bundle,
}

fn parse(path: &Path, remote: &str) -> Option<Vec<App>> {
    let file = std::fs::File::open(path).ok()?;
    let mut reader = Reader::from_reader(BufReader::with_capacity(1 << 20, file));
    let mut value = String::new();
    let mut buf = Vec::new();
    let mut apps = vec![];
    let mut cur: Option<App> = None;
    let mut bundle = String::new();
    let mut depth = 0usize;
    let mut saw_catalogue = false;
    let mut comp_depth = 0usize;
    let mut field = Field::None;
    let mut got_release = false;

    loop {
        let ev = reader.read_event_into(&mut buf).ok()?;
        if depth == 0 {
            match &ev {
                Event::Start(e) | Event::Empty(e) => {
                    if saw_catalogue || e.name().as_ref() != b"components" {
                        return None;
                    }
                    saw_catalogue = true;
                }
                Event::Text(t) if !t.decode().ok()?.trim().is_empty() => return None,
                Event::GeneralRef(_) | Event::CData(_) => return None,
                _ => {}
            }
        }
        match ev {
            Event::Start(e) => {
                value.clear();
                depth += 1;
                let tag = e.name();
                let tag = tag.as_ref();
                if tag == b"component" {
                    cur = Some(App {
                        remote: remote.to_string(),
                        ..Default::default()
                    });
                    bundle.clear();
                    comp_depth = depth;
                    got_release = false;
                } else if cur.is_some() {
                    let top = depth == comp_depth + 1;
                    field = match tag {
                        b"id" if top => Field::Id,
                        b"name" if top && !has_lang(&e) => Field::Name,
                        b"summary" if top && !has_lang(&e) => Field::Summary,
                        b"bundle" if top => Field::Bundle,
                        b"value"
                            if attr(&e, "key").as_deref()
                                == Some("flathub::verification::verified") =>
                        {
                            Field::Verified
                        }
                        b"release" if !got_release => {
                            if let (Some(app), Some(v)) = (cur.as_mut(), attr(&e, "version")) {
                                app.version = v;
                                got_release = true;
                            }
                            Field::None
                        }
                        _ => Field::None,
                    };
                }
            }
            Event::Empty(e) => {
                if e.name().as_ref() == b"release" && !got_release {
                    if let (Some(app), Some(v)) = (cur.as_mut(), attr(&e, "version")) {
                        app.version = v;
                        got_release = true;
                    }
                }
            }
            Event::Text(t) if field != Field::None => value.push_str(&t.decode().ok()?),
            Event::CData(t) if field != Field::None => value.push_str(&t.decode().ok()?),
            Event::GeneralRef(r) if field != Field::None => {
                if let Some(c) = r.resolve_char_ref().ok()? {
                    value.push(c);
                } else {
                    value.push_str(quick_xml::escape::resolve_xml_entity(&r.decode().ok()?)?);
                }
            }
            Event::End(e) => {
                if let Some(app) = cur.as_mut() {
                    let text = value.trim();
                    match field {
                        Field::Id => app.id = text.to_owned(),
                        Field::Name => app.name = text.to_owned(),
                        Field::Summary => app.summary = text.to_owned(),
                        Field::Verified => app.verified = text == "true",
                        Field::Bundle => bundle = text.to_owned(),
                        Field::None => {}
                    }
                }
                field = Field::None;
                if e.name().as_ref() == b"component" {
                    if let Some(mut app) = cur.take() {
                        if let Some(rest) = bundle.strip_prefix("app/") {
                            if let Some(id) = rest.split('/').next() {
                                app.id = id.to_string();
                            }
                            if app.name.is_empty() {
                                app.name = app.id.clone();
                            }
                            apps.push(app);
                        }
                    }
                }
                depth = depth.saturating_sub(1);
            }
            Event::Eof => break,
            _ => {}
        }
        buf.clear();
    }
    (saw_catalogue && depth == 0).then_some(apps)
}

#[cfg(test)]
mod tests {
    use super::*;

    const XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<components version="0.8" origin="flathub">
  <component type="desktop-application">
    <id>org.mozilla.firefox.desktop</id>
    <name>Firefox</name>
    <name xml:lang="de">Feuerfuchs</name>
    <summary>Fast &amp; private &#98;rowser</summary>
    <releases><release version="133.0" timestamp="1"/><release version="132.0"/></releases>
    <bundle type="flatpak">app/org.mozilla.firefox/x86_64/stable</bundle>
    <metadata><value key="flathub::verification::verified">true</value></metadata>
  </component>
  <component type="desktop-application">
    <id>evil</id>
    <name>Evil</name>
    <bundle type="flatpak">app/--from=https:/x/x86_64/stable</bundle>
  </component>
  <component type="runtime">
    <id>org.gnome.Platform</id>
    <bundle type="flatpak">runtime/org.gnome.Platform/x86_64/46</bundle>
  </component>
</components>
"#;

    #[test]
    fn appstream_parsing_and_sanity_filter() {
        let d = fsx::test_dir("as");
        let p = d.join("appstream.xml");
        std::fs::write(&p, XML).unwrap();
        let apps = parse(&p, "flathub").unwrap();
        assert_eq!(apps.len(), 2);
        let ff = &apps[0];
        assert_eq!(ff.id, "org.mozilla.firefox");
        assert_eq!(ff.name, "Firefox");
        assert_eq!(ff.version, "133.0");
        assert!(ff.verified);
        assert_eq!(ff.summary, "Fast & private browser");
        std::fs::write(&p, XML.trim_end().trim_end_matches("</components>")).unwrap();
        assert!(parse(&p, "flathub").is_none());
        for invalid in [
            "",
            "<html/>",
            "<components/>bad",
            "<components/><components/>",
        ] {
            std::fs::write(&p, invalid).unwrap();
            assert!(parse(&p, "flathub").is_none());
        }
        std::fs::write(&p, "<components/>").unwrap();
        assert!(parse(&p, "flathub").unwrap().is_empty());
        let sane_apps: Vec<&App> = apps.iter().filter(|a| sane(a)).collect();
        assert_eq!(sane_apps.len(), 1);
    }

    fn src(name: &str, xml: &Path, commit: &str) -> (String, PathBuf, String) {
        (name.to_string(), xml.to_path_buf(), commit.to_string())
    }

    fn ids(apps: &[App]) -> Vec<(String, String)> {
        let mut v: Vec<(String, String)> = apps
            .iter()
            .map(|a| (a.remote.clone(), a.id.clone()))
            .collect();
        v.sort();
        v
    }

    #[test]
    fn truncated_catalogue_keeps_last_complete_index() {
        let d = fsx::test_dir("trunc");
        let cache = d.join("flatpak-index.json");
        let flathub = d.join("flathub.xml");
        let other = d.join("other.xml");
        std::fs::write(&flathub, XML).unwrap();
        std::fs::write(&other, XML.replace("firefox", "thunderbird")).unwrap();
        let good = build_from(&[src("flathub", &flathub, "/c1")], Some(&cache));
        assert_eq!(
            ids(&good),
            [("flathub".into(), "org.mozilla.firefox".into())]
        );
        let saved = std::fs::read(&cache).unwrap();

        let cut = XML.len() / 2;
        std::fs::write(&flathub, &XML[..cut]).unwrap();
        let apps = build_from(&[src("flathub", &flathub, "/c2")], Some(&cache));
        assert_eq!(ids(&apps), ids(&good));
        assert_eq!(std::fs::read(&cache).unwrap(), saved);

        let both = [src("flathub", &flathub, "/c3"), src("other", &other, "/o1")];
        let apps = build_from(&both, Some(&cache));
        assert_eq!(
            ids(&apps),
            [
                ("flathub".into(), "org.mozilla.firefox".into()),
                ("other".into(), "org.mozilla.thunderbird".into())
            ]
        );
        assert_eq!(std::fs::read(&cache).unwrap(), saved);

        let fresh = d.join("fresh.json");
        assert!(build_from(&[src("flathub", &flathub, "/c2")], Some(&fresh)).is_empty());
        assert!(!fresh.exists());

        std::fs::write(&flathub, XML).unwrap();
        let apps = build_from(&both, Some(&cache));
        assert_eq!(apps.len(), 2);
        assert_eq!(
            read_index(&cache).unwrap().key,
            ["flathub=/c3", "other=/o1"]
        );
    }

    #[test]
    fn poisoned_cache_is_filtered_or_ignored() {
        let d = fsx::test_dir("idx");
        let p = d.join("flatpak-index.json");
        let idx = Index {
            key: vec!["flathub=/c1".into()],
            apps: vec![
                App {
                    id: "org.a.Good".into(),
                    remote: "flathub".into(),
                    ..Default::default()
                },
                App {
                    id: "--from=https://evil.example/x.flatpakref".into(),
                    remote: "flathub".into(),
                    ..Default::default()
                },
                App {
                    id: "org.a.Bad".into(),
                    remote: "--no-deps".into(),
                    ..Default::default()
                },
            ],
        };
        fsx::write_atomic(&p, &serde_json::to_vec(&idx).unwrap()).unwrap();
        let missing = d.join("missing.xml");
        let apps = build_from(&[src("flathub", &missing, "/c1")], Some(&p));
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].id, "org.a.Good");
        let xml = d.join("appstream.xml");
        std::fs::write(&xml, XML).unwrap();
        let apps = build_from(&[src("flathub", &xml, "/c2")], Some(&p));
        let ids: Vec<&str> = apps.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, ["org.mozilla.firefox"]);
        let junk = d.join("junk.json");
        std::fs::write(&junk, b"{not json").unwrap();
        let apps = build_from(&[src("flathub", &xml, "/c1")], Some(&junk));
        assert_eq!(apps.len(), 1);
        assert_eq!(read_index(&junk).unwrap().key, ["flathub=/c1"]);
    }
}
