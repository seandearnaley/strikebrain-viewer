use std::cell::OnceCell;
use std::collections::HashMap;

use hayro::hayro_interpret::TransformExt as _;
use hayro::hayro_syntax::Pdf;
use hayro::hayro_syntax::object::{Array, Dict, MaybeRef, Name, Object, ObjectIdentifier, Rect};
use hayro::hayro_syntax::page::Page;
use hayro::kurbo::Point;

use super::wire::{Link, Target};

const MOST_ANNOTATIONS: usize = 10_000;
const MOST_NAMES: usize = 50_000;

pub(super) struct Links<'a> {
    pdf: &'a Pdf,
    pages: HashMap<ObjectIdentifier, u32>,
    names: OnceCell<HashMap<Vec<u8>, Target>>,
}

fn place(page: &Page<'_>, x: f64, y: f64) -> (f32, f32) {
    let turned = page.initial_transform(true).to_kurbo() * Point::new(x, y);
    let (width, height) = page.render_dimensions();
    #[expect(
        clippy::cast_possible_truncation,
        reason = "a share of the page, kept between 0 and 1"
    )]
    let share = |at: f64, whole: f32| (at / f64::from(whole)).clamp(0., 1.) as f32;
    (share(turned.x, width), share(turned.y, height))
}

impl<'a> Links<'a> {
    pub(super) fn new(pdf: &'a Pdf) -> Self {
        let pages = (0..)
            .zip(pdf.pages().iter())
            .filter_map(|(at, page)| Some((page.raw().obj_id()?, at)))
            .collect();
        Self {
            pdf,
            pages,
            names: OnceCell::new(),
        }
    }

    pub(super) fn on(&self, page: &Page<'a>) -> Vec<Link> {
        let Some(annotations) = page.raw().get::<Array<'_>>("Annots") else {
            return Vec::new();
        };
        annotations
            .iter::<Dict<'_>>()
            .take(MOST_ANNOTATIONS)
            .filter_map(|annotation| self.link(page, &annotation))
            .collect()
    }

    fn link(&self, page: &Page<'a>, annotation: &Dict<'a>) -> Option<Link> {
        if annotation.get::<Name<'_>>("Subtype")?.as_ref() != b"Link" {
            return None;
        }
        let area = annotation.get::<Rect>("Rect")?;
        let target = match annotation.get::<Dict<'_>>("A") {
            Some(action) => self.action(&action)?,
            None => self.destination(&annotation.get::<Object<'_>>("Dest")?)?,
        };
        let (from, to) = (place(page, area.x0, area.y0), place(page, area.x1, area.y1));
        Some(Link {
            left: from.0.min(to.0),
            top: from.1.min(to.1),
            right: from.0.max(to.0),
            bottom: from.1.max(to.1),
            target,
        })
    }

    fn action(&self, action: &Dict<'a>) -> Option<Target> {
        match action.get::<Name<'_>>("S")?.as_ref() {
            b"URI" => {
                let address = action.get::<Object<'_>>("URI")?.into_string()?;
                let address = std::str::from_utf8(address.as_bytes()).ok()?;
                Some(Target::Address(address.to_owned()))
            }
            b"GoTo" => self.destination(&action.get::<Object<'_>>("D")?),
            _ => None,
        }
    }

    fn destination(&self, destination: &Object<'a>) -> Option<Target> {
        match destination {
            Object::Name(name) => self.named(name.as_ref()),
            Object::String(name) => self.named(name.as_bytes()),
            explicit => self.explicit(explicit),
        }
    }

    fn explicit(&self, destination: &Object<'a>) -> Option<Target> {
        let place_in = match destination {
            Object::Array(array) => array.clone(),
            Object::Dict(dict) => dict.get::<Array<'_>>("D")?,
            _ => return None,
        };
        let at = match place_in.raw_iter().next()? {
            MaybeRef::Ref(page) => *self.pages.get(&page.into())?,
            MaybeRef::NotRef(page) => u32::try_from(page.into_i32()?).ok()?,
        };
        let page = self.pdf.pages().get(at as usize)?;
        let parts: Vec<Object<'_>> = place_in.iter::<Object<'_>>().take(6).collect();
        let number = |ix: usize| parts.get(ix).cloned().and_then(Object::into_f32);
        let kind = parts.get(1).cloned().and_then(Object::into_name);
        let (left, top) = match kind.as_deref() {
            Some(b"XYZ") => (number(2), number(3)),
            Some(b"FitH" | b"FitBH") => (None, number(2)),
            Some(b"FitR") => (number(2), number(5)),
            _ => (None, None),
        };
        let down = top.map_or(0., |top| {
            place(page, f64::from(left.unwrap_or(0.)), f64::from(top)).1
        });
        Some(Target::Page { page: at, down })
    }

    fn named(&self, name: &[u8]) -> Option<Target> {
        self.names.get_or_init(|| self.names()).get(name).cloned()
    }

    fn names(&self) -> HashMap<Vec<u8>, Target> {
        let mut names = HashMap::new();
        let xref = self.pdf.pages().xref();
        let Some(root) = xref.get::<Dict<'_>>(xref.root_id()) else {
            return names;
        };
        if let Some(plain) = root.get::<Dict<'_>>("Dests") {
            for name in plain.keys().take(MOST_NAMES) {
                let target = plain.get::<Object<'_>>(&name);
                if let Some(target) = target.and_then(|target| self.explicit(&target)) {
                    names.insert(name.to_vec(), target);
                }
            }
        }
        let tree = root.get::<Dict<'_>>("Names");
        let mut next: Vec<Dict<'_>> = tree
            .and_then(|tree| tree.get::<Dict<'_>>("Dests"))
            .into_iter()
            .collect();
        let mut seen = 0;
        while let Some(branch) = next.pop() {
            if let Some(leaves) = branch.get::<Array<'_>>("Names") {
                let mut leaves = leaves.iter::<Object<'_>>();
                while let (Some(name), Some(target)) = (leaves.next(), leaves.next()) {
                    seen += 1;
                    if let (Some(name), Some(target)) = (name.into_string(), self.explicit(&target))
                    {
                        names.insert(name.as_bytes().to_vec(), target);
                    }
                }
            }
            seen += 1;
            if seen > MOST_NAMES {
                break;
            }
            if let Some(branches) = branch.get::<Array<'_>>("Kids") {
                next.extend(branches.iter::<Dict<'_>>().take(MOST_NAMES));
            }
        }
        names
    }
}
