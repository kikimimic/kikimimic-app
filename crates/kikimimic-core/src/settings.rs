//! The user's settings, persisted as `settings.toml` in the data directory.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::catalog::{Catalog, ModelKind};
use crate::domain::LanguagePolicy;
use crate::glossary::Glossary;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    pub languages: LanguagePolicy,
    #[serde(default)]
    pub glossary: Glossary,
    pub asr_model: String,
    /// `None`: no translation model chosen.
    pub mt_model: Option<String>,
    /// Empty the session screen when a recording starts.
    #[serde(default)]
    pub clear_on_start: bool,
    /// Opt in to persisting microphone-only sessions.
    #[serde(default)]
    pub save_face_to_face: bool,
    /// Where recordings are written, under which name and in which format.
    #[serde(default = "crate::destinations::defaults")]
    pub destinations: Vec<crate::destinations::Destination>,
    /// The coding agent questions and minutes go to; none until chosen,
    /// because choosing one is choosing to send transcripts to its company.
    #[serde(default)]
    pub agent: Option<crate::agent::Agent>,
    /// Record calendar meetings by themselves (meeting::MeetingPolicy).
    #[serde(default)]
    pub auto_record: bool,
    /// The app's own wording: "en" or "ja"; `None` follows the OS.
    #[serde(default)]
    pub ui_language: Option<String>,
    /// Which one-time moves [`Settings::load`] has applied; files saved
    /// before it existed read as 0.
    #[serde(default)]
    pub version: u32,
}

/// 1: a Japanese-only user still on the catalog's default recognizer moves
/// to the Japanese default (Haas v1.5), which did not exist before.
const VERSION: u32 = 1;

impl Settings {
    pub fn defaults(catalog: &Catalog) -> Self {
        let languages = LanguagePolicy::default();
        Self {
            asr_model: catalog.default_asr(&languages.spoken).to_string(),
            languages,
            glossary: Glossary::default(),
            mt_model: catalog.defaults.mt.clone(),
            clear_on_start: false,
            save_face_to_face: false,
            destinations: crate::destinations::defaults(),
            agent: None,
            auto_record: false,
            ui_language: None,
            version: VERSION,
        }
    }

    /// Switches to the new spoken languages' default recognizer when the
    /// languages change and the recognizer was the old ones' default, so a
    /// recognizer the user chose stays chosen.
    pub fn follow_language_default(mut self, old: &Settings, catalog: &Catalog) -> Self {
        let (before, after) = (&old.languages.spoken, &self.languages.spoken);
        if before != after
            && self.asr_model == old.asr_model
            && old.asr_model == catalog.default_asr(before)
        {
            self.asr_model = catalog.default_asr(after).to_string();
        }
        self
    }

    /// The saved settings, or the defaults when there are none or they no
    /// longer make sense (a model removed from the catalog).
    pub fn load(path: &Path, catalog: &Catalog) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|text| toml::from_str::<Self>(&text).ok())
            .filter(|s| s.validate(catalog).is_ok())
            .map(|s| s.migrate(catalog))
            .unwrap_or_else(|| Self::defaults(catalog))
    }

    /// Not saved here: until the next save it is redone on each load, to
    /// the same result.
    fn migrate(mut self, catalog: &Catalog) -> Self {
        if self.version < 1 && self.asr_model == catalog.defaults.asr {
            self.asr_model = catalog.default_asr(&self.languages.spoken).to_string();
        }
        self.version = VERSION;
        self
    }

    pub fn validate(&self, catalog: &Catalog) -> Result<(), String> {
        self.glossary.validate()?;
        let kind = |id: &str| catalog.get(id).map(|m| m.kind);
        if kind(&self.asr_model) != Some(ModelKind::Asr) {
            return Err(format!(
                "{} is not a speech recognition model",
                self.asr_model
            ));
        }
        if let Some(mt) = &self.mt_model {
            if kind(mt) != Some(ModelKind::Mt) {
                return Err(format!("{mt} is not a translation model"));
            }
        }
        Ok(())
    }

    /// Write atomically: a crash mid-save keeps the previous file.
    pub fn save(&self, path: &Path) -> Result<(), String> {
        let text = toml::to_string(self).map_err(|e| e.to_string())?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, path).map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{Lang, Spoken};
    use crate::glossary::GlossaryEntry;

    fn path(label: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "kikimimic-settings-{label}-{}.toml",
            std::process::id()
        ))
    }

    #[test]
    fn settings_survive_a_restart() {
        let c = Catalog::builtin();
        let mut s = Settings::defaults(c);
        s.languages.spoken = Spoken::One(Lang::parse("en").unwrap());
        s.languages.target = None;
        s.glossary.entries.push(GlossaryEntry {
            wrong: "きき耳".into(),
            right: "Kikimimic".into(),
        });
        s.mt_model = Some("plamo-3-translate-2b-q4_k_m".into());
        let p = path("roundtrip");
        s.save(&p).unwrap();
        assert_eq!(Settings::load(&p, c), s);
        std::fs::remove_file(p).unwrap();
    }

    #[test]
    fn the_recognizer_follows_the_spoken_languages_until_one_is_chosen() {
        let c = Catalog::builtin();
        let ja = Spoken::One(Lang::parse("ja").unwrap());
        let old = Settings::defaults(c);
        let mut new = old.clone();
        new.languages.spoken = ja.clone();
        assert_eq!(
            new.follow_language_default(&old, c).asr_model,
            "haas-ja-v1.5-q8_0"
        );

        let mut chosen = old.clone();
        chosen.asr_model = "haas-ja-v1.0-q4_k".into();
        let mut new = chosen.clone();
        new.languages.spoken = ja;
        assert_eq!(
            new.follow_language_default(&chosen, c).asr_model,
            "haas-ja-v1.0-q4_k"
        );
    }

    #[test]
    fn choosing_a_recognizer_is_not_undone_by_the_language_default() {
        let c = Catalog::builtin();
        let old = Settings::defaults(c);
        let mut new = old.clone();
        new.asr_model = "haas-ja-v1.0-q8_0".into();
        assert_eq!(
            new.follow_language_default(&old, c).asr_model,
            "haas-ja-v1.0-q8_0"
        );
    }

    /// Settings saved before Haas v1.5 was the Japanese default.
    fn saved_before_haas_v15(spoken: &str, asr: &str) -> String {
        format!(
            "asr_model = \"{asr}\"\n[languages]\nspoken = {spoken}\ntarget = \"ja\"\nmutual = false\n"
        )
    }

    #[test]
    fn a_japanese_only_user_on_whisper_moves_to_haas_v15_once() {
        let c = Catalog::builtin();
        let p = path("migrate-ja");
        std::fs::write(
            &p,
            saved_before_haas_v15("[\"ja\"]", "whisper-large-v3-turbo-q8_0"),
        )
        .unwrap();
        let s = Settings::load(&p, c);
        assert_eq!(s.asr_model, "haas-ja-v1.5-q8_0");

        let mut back = s;
        back.asr_model = "whisper-large-v3-turbo-q8_0".into();
        back.save(&p).unwrap();
        assert_eq!(
            Settings::load(&p, c).asr_model,
            "whisper-large-v3-turbo-q8_0",
            "choosing Whisper again after the move sticks"
        );
        std::fs::remove_file(p).unwrap();
    }

    #[test]
    fn the_move_spares_other_languages_and_other_recognizers() {
        let c = Catalog::builtin();
        for (label, spoken, asr) in [
            (
                "migrate-jaen",
                "[\"ja\", \"en\"]",
                "whisper-large-v3-turbo-q8_0",
            ),
            ("migrate-haas10", "[\"ja\"]", "haas-ja-v1.0-q4_k"),
        ] {
            let p = path(label);
            std::fs::write(&p, saved_before_haas_v15(spoken, asr)).unwrap();
            assert_eq!(Settings::load(&p, c).asr_model, asr, "{label}");
            std::fs::remove_file(p).unwrap();
        }
    }

    #[test]
    fn automatic_recording_is_off_until_turned_on() {
        let c = Catalog::builtin();
        assert!(!Settings::defaults(c).auto_record);
        let p = path("auto");
        let mut s = Settings::defaults(c);
        s.auto_record = true;
        s.save(&p).unwrap();
        assert!(Settings::load(&p, c).auto_record);
        std::fs::remove_file(p).unwrap();
    }

    #[test]
    fn the_ui_language_follows_the_os_until_chosen() {
        let c = Catalog::builtin();
        assert_eq!(Settings::defaults(c).ui_language, None);
        let p = path("ui-language");
        let mut s = Settings::defaults(c);
        s.ui_language = Some("ja".into());
        s.save(&p).unwrap();
        assert_eq!(Settings::load(&p, c).ui_language.as_deref(), Some("ja"));
        std::fs::remove_file(p).unwrap();
    }

    #[test]
    fn no_agent_is_chosen_until_the_user_picks_one() {
        let c = Catalog::builtin();
        assert_eq!(Settings::defaults(c).agent, None);
        let p = path("agent");
        let mut s = Settings::defaults(c);
        s.agent = Some(crate::agent::Agent::Codex);
        s.save(&p).unwrap();
        assert_eq!(
            Settings::load(&p, c).agent,
            Some(crate::agent::Agent::Codex)
        );
        std::fs::remove_file(p).unwrap();
    }

    #[test]
    fn settings_saved_before_destinations_existed_get_the_default_one() {
        let c = Catalog::builtin();
        let p = path("pre-destinations");
        let mut old = toml::Table::try_from(Settings::defaults(c)).unwrap();
        old.remove("destinations");
        std::fs::write(&p, toml::to_string(&old).unwrap()).unwrap();
        let loaded = Settings::load(&p, c);
        assert_eq!(loaded.destinations, crate::destinations::defaults());
        std::fs::remove_file(p).unwrap();
    }

    #[test]
    fn missing_or_stale_settings_fall_back_to_the_defaults() {
        let c = Catalog::builtin();
        assert_eq!(Settings::load(&path("absent"), c), Settings::defaults(c));
        let p = path("stale");
        let mut s = Settings::defaults(c);
        s.asr_model = "removed-model".into();
        std::fs::write(&p, toml::to_string(&s).unwrap()).unwrap();
        assert_eq!(Settings::load(&p, c), Settings::defaults(c));
        std::fs::remove_file(p).unwrap();
    }

    #[test]
    fn settings_saved_before_clear_on_start_existed_still_load() {
        let c = Catalog::builtin();
        let mut s = Settings::defaults(c);
        s.mt_model = None;
        let text = toml::to_string(&s)
            .unwrap()
            .replace("clear_on_start = false\n", "");
        let p = path("no-clear-on-start");
        std::fs::write(&p, text).unwrap();
        assert_eq!(Settings::load(&p, c), s);
        std::fs::remove_file(p).unwrap();
    }

    #[test]
    fn a_translation_model_cannot_be_chosen_for_recognition() {
        let c = Catalog::builtin();
        let mut s = Settings::defaults(c);
        s.asr_model = "qwen3-4b-instruct-2507-q4_k_m".into();
        assert!(s.validate(c).is_err());
    }
}
