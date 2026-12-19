//! `models/catalog.toml`: every downloadable model, embedded at build time.

use std::collections::BTreeMap;

use serde::Deserialize;

use crate::domain::{Lang, Spoken};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelKind {
    Asr,
    Vad,
    Mt,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct License {
    pub name: String,
    pub url: Option<String>,
    /// The user must accept it before the model is downloaded.
    #[serde(default)]
    pub requires_acceptance: bool,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct FileSpec {
    pub name: String,
    pub url: String,
    pub sha256: String,
    pub bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct ModelEntry {
    pub id: String,
    pub kind: ModelKind,
    /// The engine that loads it, as registered in the app's EngineRegistry.
    pub engine: String,
    pub title: String,
    pub license: License,
    #[serde(default)]
    pub requires: Vec<String>,
    /// Empty for a model the OS provides: nothing to download, always ready.
    pub files: Vec<FileSpec>,
    /// The languages a recognizer hears; empty means any.
    #[serde(default)]
    pub languages: Vec<Lang>,
    /// Opaque to the core; the engine parses it (e.g. `prompt = "plamo3"`).
    #[serde(default)]
    pub options: toml::Table,
    /// The engine can re-recognize a recording with word times.
    #[serde(default)]
    pub word_timing: bool,
}

impl ModelEntry {
    /// The spoken languages this model cannot recognize.
    pub fn unheard<'a>(&'a self, spoken: &'a Spoken) -> impl Iterator<Item = &'a Lang> {
        spoken
            .iter()
            .filter(|l| !self.languages.is_empty() && !self.languages.contains(l))
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct Defaults {
    pub asr: String,
    /// The recognizer for one spoken language, by its code, over `asr`.
    #[serde(default)]
    pub asr_by_language: BTreeMap<String, String>,
    pub mt: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Catalog {
    pub defaults: Defaults,
    #[serde(rename = "model")]
    models: Vec<ModelEntry>,
}

impl Catalog {
    /// The catalog shipped with this build.
    pub fn builtin() -> &'static Catalog {
        static CATALOG: std::sync::OnceLock<Catalog> = std::sync::OnceLock::new();
        CATALOG.get_or_init(|| {
            Self::parse(include_str!("../../../models/catalog.toml"))
                .expect("models/catalog.toml is valid (checked by its test)")
        })
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        let catalog: Self = toml::from_str(text).map_err(|e| e.to_string())?;
        catalog.validate()?;
        Ok(catalog)
    }

    pub fn get(&self, id: &str) -> Option<&ModelEntry> {
        self.models.iter().find(|m| m.id == id)
    }

    pub fn models(&self) -> &[ModelEntry] {
        &self.models
    }

    /// The recognizer a new user speaking `spoken` starts with.
    pub fn default_asr(&self, spoken: &Spoken) -> &str {
        let by_language = match spoken {
            Spoken::One(lang) => self.defaults.asr_by_language.get(lang.as_str()),
            Spoken::Two(..) => None,
        };
        by_language.unwrap_or(&self.defaults.asr)
    }

    /// The recognizer word timing runs on: `selected` when it can time words,
    /// else the first `ready` one that can, else `selected` (whose engine then
    /// says why it cannot).
    pub fn word_timing_asr<'a>(
        &'a self,
        selected: &'a str,
        ready: impl Fn(&str) -> bool,
    ) -> &'a str {
        if self.get(selected).is_some_and(|m| m.word_timing) {
            return selected;
        }
        self.models
            .iter()
            .find(|m| m.kind == ModelKind::Asr && m.word_timing && ready(&m.id))
            .map_or(selected, |m| m.id.as_str())
    }

    /// The entry and everything it requires, requirements first.
    pub fn with_requirements(&self, id: &str) -> Result<Vec<&ModelEntry>, String> {
        let entry = self.get(id).ok_or_else(|| format!("unknown model: {id}"))?;
        let mut out = Vec::new();
        for req in &entry.requires {
            out.extend(self.with_requirements(req)?);
        }
        out.push(entry);
        Ok(out)
    }

    fn validate(&self) -> Result<(), String> {
        let mut seen = BTreeMap::new();
        for m in &self.models {
            if seen.insert(m.id.as_str(), ()).is_some() {
                return Err(format!("duplicate model id: {}", m.id));
            }
            for f in &m.files {
                let hex = f.sha256.len() == 64 && f.sha256.bytes().all(|b| b.is_ascii_hexdigit());
                if !hex {
                    return Err(format!("{}: {} needs a sha256", m.id, f.name));
                }
                if f.name.contains('/') || f.name.contains("..") {
                    return Err(format!(
                        "{}: file name {} must be a plain name",
                        m.id, f.name
                    ));
                }
            }
        }
        for m in &self.models {
            for r in &m.requires {
                if !seen.contains_key(r.as_str()) {
                    return Err(format!("{} requires unknown model {r}", m.id));
                }
            }
        }
        let kind_of = |id: &str| self.get(id).map(|m| m.kind);
        if kind_of(&self.defaults.asr) != Some(ModelKind::Asr) {
            return Err(format!(
                "default asr {} is not an asr model",
                self.defaults.asr
            ));
        }
        for (lang, id) in &self.defaults.asr_by_language {
            let hears = self.get(id).is_some_and(|m| {
                m.kind == ModelKind::Asr
                    && (m.languages.is_empty() || m.languages.iter().any(|l| l.as_str() == lang))
            });
            if !hears {
                return Err(format!(
                    "default asr for {lang}, {id}, is not an asr model hearing it"
                ));
            }
        }
        if let Some(mt) = &self.defaults.mt {
            if kind_of(mt) != Some(ModelKind::Mt) {
                return Err(format!("default mt {mt} is not an mt model"));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shipped_catalog_is_valid() {
        let c = Catalog::builtin();
        assert!(c.get(&c.defaults.asr).is_some());
    }

    #[test]
    fn the_default_models_are_permissively_licensed() {
        let c = Catalog::builtin();
        for id in [Some(&c.defaults.asr), c.defaults.mt.as_ref()]
            .into_iter()
            .flatten()
        {
            for m in c.with_requirements(id).unwrap() {
                assert!(!m.license.requires_acceptance, "{} is a default", m.id);
            }
        }
    }

    #[test]
    fn plamo_asks_for_its_license_first() {
        let plamo = Catalog::builtin()
            .get("plamo-3-translate-2b-q4_k_m")
            .unwrap();
        assert!(plamo.license.requires_acceptance);
    }

    #[test]
    fn haas_hears_japanese_only_and_whisper_hears_any_language() {
        let c = Catalog::builtin();
        let both = Spoken::Two(Lang::parse("ja").unwrap(), Lang::parse("en").unwrap());
        let unheard = |id: &str| -> Vec<String> {
            let m = c.get(id).unwrap();
            m.unheard(&both).map(|l| l.as_str().to_string()).collect()
        };
        assert_eq!(unheard("haas-ja-v1.0-q8_0"), ["en"]);
        assert_eq!(unheard("haas-ja-v1.0-q4_k"), ["en"]);
        assert!(unheard("whisper-large-v3-turbo-q8_0").is_empty());
    }

    #[test]
    fn japanese_alone_defaults_to_streaming_haas_and_anything_else_to_whisper() {
        let c = Catalog::builtin();
        let lang = |code| Lang::parse(code).unwrap();
        assert_eq!(c.default_asr(&Spoken::One(lang("ja"))), "haas-ja-v1.5-q8_0");
        assert_eq!(
            c.default_asr(&Spoken::Two(lang("ja"), lang("en"))),
            "whisper-large-v3-turbo-q8_0"
        );
        assert_eq!(
            c.default_asr(&Spoken::One(lang("en"))),
            "whisper-large-v3-turbo-q8_0"
        );
    }

    #[test]
    fn word_timing_runs_on_a_ready_model_that_can_time_words() {
        let c = Catalog::builtin();
        let whisper = "whisper-large-v3-turbo-q8_0";
        let haas = "haas-ja-v1.0-q8_0";
        assert_eq!(c.word_timing_asr(haas, |_| true), whisper);
        assert_eq!(c.word_timing_asr(whisper, |_| false), whisper);
        // Nothing ready can time words: keep the selection so its error explains why.
        assert_eq!(c.word_timing_asr(haas, |id| id == haas), haas);
    }

    #[test]
    fn requirements_come_before_the_model_that_needs_them() {
        let ids: Vec<_> = Catalog::builtin()
            .with_requirements("whisper-large-v3-turbo-q8_0")
            .unwrap()
            .into_iter()
            .map(|m| m.id.as_str())
            .collect();
        assert_eq!(ids, ["silero-vad-v5.1.2", "whisper-large-v3-turbo-q8_0"]);
    }

    #[test]
    fn a_file_name_cannot_escape_the_models_directory() {
        let text = r#"
            [defaults]
            asr = "a"
            [[model]]
            id = "a"
            kind = "asr"
            engine = "x"
            title = "a"
            license = { name = "MIT" }
            files = [{ name = "../evil", url = "u", sha256 = "0000000000000000000000000000000000000000000000000000000000000000", bytes = 1 }]
        "#;
        assert!(Catalog::parse(text).unwrap_err().contains("plain name"));
    }
}
