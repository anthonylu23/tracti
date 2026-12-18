//! Resume once after an installed update, including an automatic install
//! followed by a normal quit. Never persist an editor or its text.
use crate::{
    settings::RANGES,
    state::{State, View},
};
use rune::WindowPlacement;
use serde::{Deserialize, Serialize};
use std::{fs, io::Write, path::Path};
use tracti_model::{Bucket, Dim, NodeId};

#[derive(Serialize, Deserialize)]
pub struct Restart {
    tag: String,
    view: String,
    range: String,
    flat: bool,
    group_by: Vec<Dim>,
    filters: Vec<NodeId>,
    bucket: Option<Bucket>,
    efficiency: Dim,
    frame: Option<Frame>,
}

#[derive(Serialize, Deserialize)]
struct Frame {
    position: (i32, i32),
    size: (u32, u32),
    scale: f64,
    maximized: bool,
    full_screen: bool,
}

impl Restart {
    // Save before spawning the new process. For an automatic install
    // without an immediate restart, the quit hook takes the snapshot.
    pub fn relaunch(s: &mut State) -> anyhow::Result<()> {
        Self::save(s)?;
        s.updates.relaunch()?;
        // Do not rewrite a snapshot the child may already have consumed.
        s.updates.installed = None;
        Ok(())
    }

    pub fn save(s: &State) -> anyhow::Result<()> {
        let (Some(release), Some(settings)) = (&s.updates.installed, &s.settings_path) else {
            return Ok(());
        };
        let snapshot = Self {
            tag: release.tag.clone(),
            view: s.view.key().into(),
            range: s.range.label().into(),
            flat: s.flat,
            group_by: s.explore.group_by.clone(),
            filters: s.explore.filters.clone(),
            bucket: s.explore.bucket,
            efficiency: s.efficiency_group,
            frame: s.placement.map(|p| Frame {
                position: p.position,
                size: p.content_size,
                scale: p.scale,
                maximized: p.maximized,
                full_screen: p.full_screen,
            }),
        };
        let dir = settings.parent().unwrap();
        fs::create_dir_all(dir)?;
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        file.write_all(toml::to_string(&snapshot)?.as_bytes())?;
        file.persist(settings.with_extension("restart.toml"))?;
        Ok(())
    }

    pub fn take(settings: &Path) -> Option<Self> {
        let path = settings.with_extension("restart.toml");
        let text = fs::read_to_string(&path).ok()?;
        fs::remove_file(path).ok()?;
        let restart: Self = toml::from_str(&text).ok()?;
        (restart.tag == format!("v{}", tracti_release::VERSION)).then_some(restart)
    }

    pub fn placement(&self) -> Option<WindowPlacement> {
        let p = self.frame.as_ref()?;
        Some(WindowPlacement {
            position: p.position,
            content_size: p.size,
            scale: p.scale,
            maximized: p.maximized,
            full_screen: p.full_screen,
            ..Default::default()
        })
    }

    pub fn restore(self, s: &mut State) {
        s.view = View::ALL
            .into_iter()
            .chain([View::Settings])
            .find(|v| v.key() == self.view)
            .unwrap_or(View::Overview);
        if s.view == View::Settings {
            s.check_login_item();
        }
        if let Some(range) = RANGES.into_iter().find(|r| r.label() == self.range) {
            s.range = range;
        }
        s.flat = self.flat;
        s.explore.group_by = self.group_by;
        s.explore.filters = self.filters;
        s.explore.bucket = self.bucket;
        s.efficiency_group = self.efficiency;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracti_view::nav::Range;

    #[test]
    fn only_an_updated_app_resumes_and_only_once() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("desktop.toml");
        let mut state = State::new(None);
        state.settings_path = Some(path.clone());
        state.view = View::Explore;
        state.explore.filters = vec![NodeId::Model("test".into())];
        state.explore.group_by = vec![Dim::Machine];
        state.explore.bucket = Some(Bucket::Day);
        state.range = Range::Month;
        state.placement = Some(WindowPlacement {
            position: (-20, 17),
            content_size: (900, 600),
            scale: 2.0,
            ..Default::default()
        });
        Restart::save(&state).unwrap();
        assert!(Restart::take(&path).is_none());
        for version in ["v0.0.0", &format!("v{}", tracti_release::VERSION)] {
            state.updates.installed = Some(tracti_model::Release {
                tag: version.into(),
            });
            Restart::save(&state).unwrap();
            let restart = Restart::take(&path);
            if version == "v0.0.0" {
                assert!(restart.is_none());
                continue;
            }
            let restart = restart.unwrap();
            assert_eq!(restart.placement(), state.placement);
            let mut new = State::new(None);
            restart.restore(&mut new);
            assert_eq!(new.view, View::Explore);
            assert_eq!(new.range, Range::Month);
            assert_eq!(new.explore.filters, state.explore.filters);
            assert_eq!(new.explore.group_by, state.explore.group_by);
            assert_eq!(new.explore.bucket, Some(Bucket::Day));
            assert!(Restart::take(&path).is_none());
            assert!(!path.with_extension("restart.toml").exists());
        }
    }
}
