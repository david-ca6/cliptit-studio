//! Only installed families can supply font bytes. Project files store names, never paths.
use fontique::{Blob, Collection, FontInfo};
use std::{cell::RefCell, sync::OnceLock};

pub(super) struct Family {
    pub name: String,
    face: FontInfo,
}

pub(super) fn installed() -> &'static [Family] {
    static CATALOG: OnceLock<Vec<Family>> = OnceLock::new();
    CATALOG.get_or_init(|| {
        let mut collection = Collection::new(Default::default());
        let ids = collection.family_ids().collect::<Vec<_>>();
        let mut families = ids
            .into_iter()
            .filter_map(|id| {
                let family = collection.family(id)?;
                let name = family.name();
                if name.starts_with('.')
                    || !cliptit_core::valid_subtitle_font(name)
                    || cliptit_core::SUBTITLE_FONTS
                        .iter()
                        .any(|f| f.eq_ignore_ascii_case(name))
                {
                    return None;
                }
                Some(Family {
                    name: name.to_owned(),
                    face: family.default_font()?.clone(),
                })
            })
            .collect::<Vec<_>>();
        families.sort_by_cached_key(|f| f.name.to_lowercase());
        families.dedup_by(|a, b| a.name.eq_ignore_ascii_case(&b.name));
        families
    })
}

pub(super) fn canonical_name(name: &str) -> Option<&'static str> {
    cliptit_core::SUBTITLE_FONTS
        .into_iter()
        .find(|f| f.eq_ignore_ascii_case(name))
        .or_else(|| find(name).map(|f| f.name.as_str()))
}

pub(super) fn find(name: &str) -> Option<&'static Family> {
    installed()
        .iter()
        .find(|f| f.name.eq_ignore_ascii_case(name))
}

impl Family {
    pub fn load(&'static self) -> Option<(Blob<u8>, u32)> {
        // Retain just the active face, including its index in a font collection.
        thread_local! {
            static LAST: RefCell<Option<(&'static str, Blob<u8>)>> = const { RefCell::new(None) };
        }
        LAST.with_borrow_mut(|last| {
            if last.as_ref().is_none_or(|(name, _)| *name != self.name) {
                *last = Some((&self.name, self.face.load(None)?));
            }
            Some((last.as_ref()?.1.clone(), self.face.index()))
        })
    }
}
