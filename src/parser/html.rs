//! Streaming extraction of the two small fragments used by the tracker.
//! Ignore comments, script and style contents and accept both quoted and bare attributes.
use regex::Regex;
use std::{borrow::Cow, sync::LazyLock};

static TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)<!--.*?-->|<(/?)([a-z][a-z0-9:_-]*)\b((?:[^>"']|"[^"]*"|'[^']*')*)>"#)
        .unwrap()
});
static ATTRIBUTE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)([^\s"'=<>/]+)\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'=<>]+))"#).unwrap()
});

pub struct Tag<'a> {
    pub name: String,
    pub close: bool,
    attrs: &'a str,
}

impl<'a> Tag<'a> {
    pub fn attr(&self, name: &str) -> Option<Cow<'a, str>> {
        let attrs = ATTRIBUTE
            .captures_iter(self.attrs)
            .find(|m| m[1].eq_ignore_ascii_case(name))?;
        let value = (2..=4).find_map(|i| attrs.get(i))?;
        Some(htmlize::unescape_attribute(value.as_str()))
    }

    pub fn id(&self, name: &str) -> bool {
        self.attr("id").as_deref() == Some(name)
    }
}

pub enum Event<'a> {
    Tag(Tag<'a>),
    Text(Cow<'a, str>),
}

pub fn walk<'a>(html: &'a str, mut visit: impl FnMut(Event<'a>)) {
    let mut skip = None;
    let mut pos = 0;
    for tag in TAG.captures_iter(html) {
        let full = tag.get(0).unwrap();
        if pos < full.start() && skip.is_none() {
            let text = &html[pos..full.start()];
            if !text.is_empty() {
                visit(Event::Text(htmlize::unescape(text)));
            }
        }
        pos = full.end();
        let Some(name) = tag.get(2) else { continue };
        let name = name.as_str().to_ascii_lowercase();
        let close = &tag[1] == "/";
        if let Some(skipped) = &skip {
            if close && &name == skipped {
                skip = None;
            }
        } else if !close && matches!(name.as_str(), "style" | "script") {
            skip = Some(name);
        } else {
            visit(Event::Tag(Tag {
                name,
                close,
                attrs: tag.get(3).unwrap().as_str(),
            }));
        }
    }
    if pos < html.len() && skip.is_none() {
        visit(Event::Text(htmlize::unescape(&html[pos..])));
    }
}
