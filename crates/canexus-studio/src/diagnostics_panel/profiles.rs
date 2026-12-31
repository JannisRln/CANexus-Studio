//! Shared UDS settings are normal project objects. Only Project Save writes files.
use super::*;
use crate::{project_pages::Home, project_ui::ProjectUi, uds_live::Target};
use canexus_core::uds::{ReadDtc, Request};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    schema_version: u32,
    id: String,
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    catalog: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    favorites: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    polling_ms: BTreeMap<String, u64>,
    transport: Target,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    requests: BTreeMap<String, String>,
}

fn sid(service: Service) -> &'static str {
    match service {
        Service::ReadDid => "22",
        Service::WriteDid => "2E",
        Service::ReadDtc => "19",
        Service::ClearDtc => "14",
        Service::SessionControl => "10",
        Service::EcuReset => "11",
        Service::TesterPresent => "3E",
    }
}

fn saved_read(text: &str) -> Result<Request, String> {
    let bytes = parse_hex_bytes(text).map_err(|e| e.to_string())?;
    let request = request_from_bytes(&bytes).map_err(|e| e.to_string())?;
    if !matches!(
        request,
        Request::ReadDataByIdentifier { .. } | Request::ReadDtcInformation(_)
    ) {
        return Err("Only DID and DTC reads can be shared".into());
    }
    Ok(request)
}

impl Profile {
    fn services(&self) -> Result<Vec<Service>, String> {
        let mut services = Vec::new();
        for code in &self.favorites {
            let service = Service::ALL
                .into_iter()
                .find(|&s| sid(s).eq_ignore_ascii_case(code))
                .ok_or("Unknown favorite SID")?;
            if services.contains(&service) {
                return Err("Duplicate favorite SID".into());
            }
            services.push(service);
        }
        Ok(services)
    }

    fn validate(&self, id: &str, home: &Home, channels: &[String]) -> Result<(), String> {
        if self.schema_version != 1
            || !canexus_project::valid_page_name(id)
            || id != self.id
            || self.name.trim().is_empty()
            || self.name.len() > 128
        {
            return Err(
                "Use a profile ID starting with a lowercase letter and a nonempty name".into(),
            );
        }
        if self.polling_ms.len() > 64
            || self.polling_ms.iter().any(|(did, ms)| {
                did.len() != 4
                    || !did
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_lowercase())
                    || !sampling::RATES.contains(ms)
            })
        {
            return Err(
                "Expected up to 64 uppercase four-digit DIDs with supported polling intervals"
                    .into(),
            );
        }
        self.transport.validate()?;
        if !channels.contains(&self.transport.channel) {
            return Err(format!("Missing channel {}", self.transport.channel));
        }
        if let Some(file) = &self.catalog {
            let path = home.opened(file.as_ref())?;
            if !path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|ext| {
                    matches!(ext.to_ascii_lowercase().as_str(), "odx" | "odx-d" | "pdx")
                })
            {
                return Err("Expected a project-relative ODX-D or PDX file".into());
            }
        }
        self.services()?;
        if self.requests.len() > 64 {
            return Err("At most 64 saved reads per ECU".into());
        }
        for (name, read) in &self.requests {
            if name.trim().is_empty() || name.len() > 96 || name.chars().any(char::is_control) {
                return Err("Invalid read name".into());
            }
            saved_read(read)?;
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Profiles {
    home: Option<Home>,
    pub(super) channels: Vec<String>,
    files: BTreeMap<String, String>,
    entries: BTreeMap<String, Result<Profile, String>>,
    active: Option<String>,
    id: String,
    name: String,
    read_name: String,
    change: Option<Profile>,
    error: Option<String>,
    staged: bool,
    hidden: bool,
}

impl Profiles {
    pub(super) fn follow(&mut self, project: &ProjectUi) {
        let Some(open) = project.open_project() else {
            *self = Self::default();
            return;
        };
        if !self.home.as_ref().is_some_and(|h| h.is_of(open)) {
            *self = Self {
                home: Some(Home::of(open)),
                channels: open.definition.channels.keys().cloned().collect(),
                ..Default::default()
            };
        }
        if project
            .diagnostic_profiles()
            .eq(self.files.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        {
            return;
        }
        let home = self.home.as_ref().expect("open project");
        self.files = project
            .diagnostic_profiles()
            .map(|(k, v)| (k.into(), v.into()))
            .collect();
        self.entries = self
            .files
            .iter()
            .map(|(id, text)| {
                let read = toml::from_str::<Profile>(text.trim_start_matches('\u{feff}'))
                    .map_err(|e| e.message().to_string())
                    .and_then(|p| {
                        p.validate(id, home, &self.channels)?;
                        Ok(p)
                    });
                (id.clone(), read)
            })
            .collect();
        if self
            .active
            .as_ref()
            .is_some_and(|id| !matches!(self.entries.get(id), Some(Ok(_))))
        {
            self.active = None;
        }
    }

    pub(super) fn ecu(&self) -> Option<&str> {
        self.active().map(|p| p.id.as_str())
    }

    pub(super) fn interval(&self, did: u16) -> u64 {
        self.active()
            .and_then(|p| p.polling_ms.get(&format!("{did:04X}")))
            .copied()
            .unwrap_or(500)
    }

    pub(super) fn stage_interval(
        &mut self,
        project: &mut ProjectUi,
        did: u16,
        ms: u64,
    ) -> Result<(), String> {
        let mut profile = self
            .active()
            .ok_or("Select an ECU profile in Diagnostics")?
            .clone();
        profile.polling_ms.insert(format!("{did:04X}"), ms);
        self.stage(project, profile)
    }

    fn active(&self) -> Option<&Profile> {
        self.entries.get(self.active.as_ref()?)?.as_ref().ok()
    }

    fn stage(&mut self, project: &mut ProjectUi, profile: Profile) -> Result<(), String> {
        profile.validate(
            &profile.id,
            self.home.as_ref().ok_or("Open a project")?,
            &self.channels,
        )?;
        let table = toml::Table::try_from(&profile).map_err(|e| e.to_string())?;
        project.stage_diagnostic_profile(&profile.id, table)?;
        self.active = Some(profile.id);
        self.staged = true;
        self.read_name.clear();
        Ok(())
    }
}

impl DiagnosticsPanel {
    pub(crate) fn show_project(
        &mut self,
        ui: &mut egui::Ui,
        snapshot: &Snapshot,
        tx: Option<&TxLink>,
        project: &mut ProjectUi,
    ) {
        self.profiles.follow(project);
        self.bus.resolve_profile_channel(&self.profiles.channels);
        self.profiles.staged &= project.configuration_dirty();
        self.show(ui, snapshot, tx);
        if let Some(change) = self.profiles.change.take() {
            self.profiles.error = self.profiles.stage(project, change).err();
        }
    }

    fn select_profile(&mut self, profile: &Profile) -> Result<(), String> {
        if self.parameters.loading() {
            return Err("Wait for the current catalog import".into());
        }
        let home = self.profiles.home.as_ref().ok_or("Open a project")?;
        profile.validate(&profile.id, home, &self.profiles.channels)?;
        let file = profile
            .catalog
            .as_ref()
            .map(|s| home.opened(s.as_ref()))
            .transpose()?;
        self.bus
            .apply_target(&profile.transport, &self.profiles.channels)?;
        self.controller.set_allow_raw(false);
        self.controller.set_allow_state_changing(false);
        self.workspace.favorites = profile.services()?;
        self.parameters.use_profile(file, home.directory.clone());
        self.profiles.active = Some(profile.id.clone());
        self.profiles.id.clone_from(&profile.id);
        self.profiles.name.clone_from(&profile.name);
        self.profiles.read_name.clear();
        self.profiles.staged = false;
        self.prepare(Service::ReadDid);
        self.parameters.open = profile.catalog.is_some();
        Ok(())
    }

    fn save_settings(&mut self, update: bool) -> Result<(), String> {
        let state = &mut self.profiles;
        let home = state.home.as_ref().ok_or("Open a project")?;
        let id = state.id.trim().to_owned();
        if update {
            if state.active.as_ref() != Some(&id) {
                return Err("Select the profile to update first".into());
            }
        } else if state.entries.contains_key(&id) {
            return Err("This ID already exists".into());
        }
        let catalog = self
            .parameters
            .path
            .as_deref()
            .map(|path| {
                home.stored(path)
                    .map(|p| p.to_string_lossy().replace('\\', "/"))
            })
            .transpose()?;
        let mut favorites: Vec<_> = self
            .workspace
            .favorites
            .iter()
            .map(|s| sid(*s).to_string())
            .collect();
        favorites.sort();
        state.change = Some(Profile {
            schema_version: 1,
            id,
            name: state.name.trim().into(),
            catalog,
            favorites,
            polling_ms: state
                .active()
                .filter(|_| update)
                .map(|p| p.polling_ms.clone())
                .unwrap_or_default(),
            transport: self.bus.profile_target(&state.channels)?,
            requests: if update {
                state.active().ok_or("Missing profile")?.requests.clone()
            } else {
                BTreeMap::new()
            },
        });
        Ok(())
    }

    pub(super) fn profile_navigation(&mut self, ui: &mut egui::Ui, offline: bool) {
        if self.profiles.home.is_none() {
            return;
        }
        if ui.available_width() >= 780.0 {
            if components::toggle_button(ui, !self.profiles.hidden, "ECUs & services", true)
                .clicked()
            {
                self.profiles.hidden = !self.profiles.hidden;
            }
            if !self.profiles.hidden {
                egui::Panel::left("uds-profiles")
                    .default_size(246.0)
                    .size_range(190.0..=340.0)
                    .show(ui, |ui| {
                        egui::ScrollArea::vertical()
                            .id_salt("uds-sidebar")
                            .show(ui, |ui| self.sidebar(ui, offline));
                    });
            }
        } else {
            components::tree_branch(ui, "uds-project", "ECUs & services", |ui| {
                egui::ScrollArea::vertical()
                    .max_height(280.0)
                    .show(ui, |ui| self.sidebar(ui, offline));
            });
        }
    }

    fn prepare_saved(&mut self, text: &str) -> Result<(), String> {
        match saved_read(text)? {
            Request::ReadDataByIdentifier { dids } => {
                self.prepare(Service::ReadDid);
                self.form.did = dids
                    .iter()
                    .map(|did| format!("{did:04X}"))
                    .collect::<Vec<_>>()
                    .join(" ");
                if let [did] = dids.as_slice() {
                    self.parameters.select_unique(*did);
                }
            }
            Request::ReadDtcInformation(sub) => {
                self.prepare(Service::ReadDtc);
                self.form.dtc_sub = match sub {
                    ReadDtc::NumberByStatusMask { mask } => {
                        self.form.mask = format!("{mask:02X}");
                        DtcSub::Count
                    }
                    ReadDtc::ByStatusMask { mask } => {
                        self.form.mask = format!("{mask:02X}");
                        DtcSub::ByMask
                    }
                    ReadDtc::SupportedDtcs => DtcSub::Supported,
                };
            }
            _ => return Err("Expected a diagnostic read".into()),
        }
        Ok(())
    }

    fn sidebar(&mut self, ui: &mut egui::Ui, offline: bool) {
        ui.strong("Project ECUs");
        let mut picked = None;
        for (id, entry) in &self.profiles.entries {
            match entry {
                Ok(profile) => {
                    if ui
                        .selectable_label(self.profiles.active.as_ref() == Some(id), &profile.name)
                        .on_hover_text(format!(
                            "{id} · {} · {} → {}",
                            profile.transport.channel,
                            profile.transport.request_id,
                            profile.transport.response_id
                        ))
                        .clicked()
                    {
                        picked = Some(profile.clone());
                    }
                }
                Err(reason) => {
                    components::status(ui, StatusKind::Warning, &format!("{id} · {reason}"));
                }
            }
        }
        if let Some(p) = picked {
            self.profiles.error = self.select_profile(&p).err();
        }
        if self.profiles.entries.is_empty() {
            components::note(ui, "Create an ECU profile from the bus settings below.");
        }
        if let Some(profile) = self.profiles.active().cloned() {
            let t = &profile.transport;
            ui.label(format!(
                "{} · {} → {}",
                t.channel, t.request_id, t.response_id
            ));
            if let Some(catalog) = &profile.catalog {
                ui.small(catalog);
            }
            if self.bus.profile_target(&self.profiles.channels).as_ref() != Ok(t) {
                components::note(ui, "Bus settings differ from this profile.");
            }
            ui.separator();
            ui.strong("Saved reads");
            for (name, raw) in &profile.requests {
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add_enabled(
                            !self.parameters.loading(),
                            egui::Button::selectable(false, name),
                        )
                        .on_hover_text(format!("Load {raw} without sending"))
                        .clicked()
                    {
                        self.profiles.error = self.prepare_saved(raw).err();
                    }
                    if components::button(ui, ButtonKind::Quiet, "Remove", true)
                        .on_hover_text(format!("Remove {name} from the project draft"))
                        .clicked()
                    {
                        let mut next = profile.clone();
                        next.requests.remove(name);
                        self.profiles.change = Some(next);
                    }
                });
            }
            let bytes = self
                .request()
                .ok()
                .filter(|r| {
                    matches!(
                        r,
                        Request::ReadDataByIdentifier { .. } | Request::ReadDtcInformation(_)
                    )
                })
                .and_then(|r| r.encode(canexus_core::uds::DEFAULT_MAX_PAYLOAD).ok())
                .map(|b| hex(&b));
            if let Some(bytes) = bytes {
                components::text_field(
                    ui,
                    "Read name",
                    egui::TextEdit::singleline(&mut self.profiles.read_name)
                        .char_limit(64)
                        .desired_width(f32::INFINITY),
                    false,
                );
                let name = self.profiles.read_name.trim();
                let label = if profile.requests.contains_key(name) {
                    "Replace read"
                } else {
                    "Add read"
                };
                if components::button(ui, ButtonKind::Quiet, label, !name.is_empty())
                    .on_hover_text(&bytes)
                    .clicked()
                {
                    let mut next = profile.clone();
                    next.requests.insert(name.into(), bytes);
                    self.profiles.change = Some(next);
                }
            } else {
                ui.small("Prepare a DID or DTC read to save it.");
            }
        }
        components::tree_branch(ui, "uds-save", "Profile settings", |ui| {
            let state = &mut self.profiles;
            components::text_field(
                ui,
                "File ID",
                egui::TextEdit::singleline(&mut state.id)
                    .hint_text("engine")
                    .char_limit(64)
                    .desired_width(f32::INFINITY),
                false,
            );
            components::text_field(
                ui,
                "ECU name",
                egui::TextEdit::singleline(&mut state.name)
                    .char_limit(96)
                    .desired_width(f32::INFINITY),
                false,
            );
            if offline {
                self.bus.offline_profile(ui, &state.channels);
            } else if let Ok(t) = self.bus.profile_target(&state.channels) {
                ui.label(format!(
                    "{} · {} → {} · {} ms",
                    t.channel, t.request_id, t.response_id, t.timeout_ms
                ));
            }
            components::note(ui,"Stores bus settings, favorites and the current project catalog. Save the project to write changes.");
            let update = state.active.as_deref() == Some(state.id.trim());
            if components::button(
                ui,
                ButtonKind::Quiet,
                if update {
                    "Update profile"
                } else {
                    "Create profile"
                },
                !self.parameters.loading(),
            )
            .clicked()
            {
                self.profiles.error = self.save_settings(update).err();
            }
        });
        if let Some(message) = &self.profiles.error {
            components::status(ui, StatusKind::Error, message);
        } else if self.profiles.staged {
            ui.small("Added to project draft. Use Save project.");
        }
        ui.separator();
        ui.strong("Services");
        for group in [
            "Favorites",
            "Session & ECU",
            "Data identifiers",
            "Fault memory",
        ] {
            if group == "Favorites" && self.workspace.favorites.is_empty() {
                continue;
            }
            egui::CollapsingHeader::new(group)
                .id_salt(("profile-services", group))
                .default_open(true)
                .show(ui, |ui| {
                    for service in Service::ALL {
                        let included = if group == "Favorites" {
                            self.workspace.favorites.contains(&service)
                        } else {
                            workspace::group(service) == group
                        };
                        if included
                            && ui
                                .selectable_label(
                                    self.mode == Mode::Form && self.form.service == service,
                                    service.label(),
                                )
                                .clicked()
                        {
                            self.prepare(service);
                        }
                    }
                });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const PROFILE: &str =
        include_str!("../../assets/demo-project/canexus/diagnostics/demo_ecu.toml");
    fn demo() -> Profile {
        toml::from_str(PROFILE).unwrap()
    }

    #[test]
    fn polling_preferences_are_inert_and_strict() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::from(dir.path());
        let channels = ["can1_powertrain".to_owned()];
        let mut profile = demo();
        profile.polling_ms.insert("0100".into(), 100);
        let text = toml::to_string(&profile).unwrap();
        let restored: Profile = toml::from_str(&text).unwrap();
        restored.validate("demo_ecu", &home, &channels).unwrap();
        assert_eq!(restored.polling_ms["0100"], 100);
        assert!(!text.contains("armed"));
        for (key, ms) in [("0100", 0), ("FFFF", 1), ("abc0", 100), ("0", 500)] {
            profile.polling_ms = BTreeMap::from([(key.into(), ms)]);
            assert!(profile.validate("demo_ecu", &home, &channels).is_err());
        }
    }

    #[test]
    fn typed_reads_only_and_no_grants_in_project_files() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::from(dir.path());
        let channels = ["can1_powertrain".to_owned()];
        let profile = demo();
        profile.validate("demo_ecu", &home, &channels).unwrap();
        assert_eq!(
            profile.services().unwrap(),
            [Service::ReadDtc, Service::ReadDid]
        );
        assert!(profile.validate("demo_ecu", &home, &[]).is_err());
        assert!(toml::from_str::<Profile>(&format!("allow_raw=true\n{PROFILE}")).is_err());
        for text in ["2E 01 00 FF", "27 02 00", "14 FF FF FF", "19 FF", "00"] {
            assert!(saved_read(text).is_err());
        }
        let mut bad = demo();
        bad.catalog = Some("../secret.odx-d".into());
        assert!(bad.validate("demo_ecu", &home, &channels).is_err());
        bad.catalog = None;
        bad.transport.request_id = "7DF".into();
        assert!(bad.validate("demo_ecu", &home, &channels).is_err());
    }

    #[test]
    fn saved_reads_rebuild_the_form_without_touching_raw_or_write_drafts() {
        let mut panel = DiagnosticsPanel::default();
        panel.load_raw(&[0x22, 0x01, 0x00]);
        panel.form.write_did = "0100".into();
        for read in [
            "19 01 08",
            "19 02 FF",
            "19 0A",
            "22 F1 90 F1 95",
            "22 F1 90",
        ] {
            panel.prepare_saved(read).unwrap();
            assert_eq!(panel.mode, Mode::Form);
            assert_eq!(hex(&panel.request().unwrap().encode(4095).unwrap()), read);
            assert!(panel.controller.history().is_empty());
            assert_eq!(panel.raw, "22 01 00");
            assert_eq!(panel.form.write_did, "0100");
        }
    }

    #[test]
    fn demo_profile_round_trip_and_relocated_catalog() {
        use std::time::{Duration, Instant};
        let dir = tempfile::tempdir().unwrap();
        let manifest = dir.path().join("canexus.toml");
        for (file, bytes) in crate::demo_project::FILES {
            let path = dir.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        }
        let project = canexus_project::load(&manifest).unwrap();
        let mut panel = DiagnosticsPanel::default();
        panel.profiles.home = Some(Home::of(&project));
        panel.profiles.channels = project.definition.channels.keys().cloned().collect();
        panel.profiles.entries.insert("demo_ecu".into(), Ok(demo()));
        panel.controller.set_allow_raw(true);
        panel.controller.set_allow_state_changing(true);
        panel.select_profile(&demo()).unwrap();
        let ctx = egui::Context::default();
        design_system::legacy_host::configure_theme(&ctx);
        let deadline = Instant::now() + Duration::from_secs(10);
        for width in [320.0, 1280.0] {
            loop {
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(width, 900.0),
                    )),
                    ..Default::default()
                };
                let mut out = ctx.run_ui(input, |ui| panel.show(ui, &Snapshot::default(), None));
                out.textures_delta.clear();
                if !panel.parameters.loading() {
                    break;
                }
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        assert!(!panel.controller.allow_state_changing());
        assert!(!panel.controller.allow_raw());
        assert!(panel.controller.history().is_empty());
        panel.parameters.select_unique(0xf190);
        assert!(panel.parameters.binding(panel.mode, &panel.form).is_some());
        panel.save_settings(true).unwrap();
        let change = panel.profiles.change.unwrap();
        assert_eq!(
            toml::Table::try_from(change).unwrap(),
            PROFILE.parse::<toml::Table>().unwrap()
        );
    }
}
