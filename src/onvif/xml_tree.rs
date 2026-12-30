//! A small response read into a tree of elements.
//!
//! For replies where a value's meaning depends on where it sits, such as the
//! encoder options. Names are matched without their namespace prefix, as in
//! the other ONVIF parsers.

use quick_xml::events::{BytesStart, Event};

use super::error::{OnvifError, OnvifResult};
use super::xml::{general_ref_content, text_content};

/// One element and what is in it.
#[derive(Debug, Default)]
pub(crate) struct Element {
    /// The name without its namespace prefix.
    pub name: String,
    attributes: Vec<(String, String)>,
    text: String,
    pub children: Vec<Element>,
}

/// How deep [`Element::parse`] reads. ONVIF replies stay under twenty levels;
/// a deeper one is not a camera's.
const MAX_DEPTH: usize = 64;

impl Element {
    /// Read a document. The result is unnamed and holds the root element.
    pub fn parse(xml: &str) -> OnvifResult<Self> {
        let mut reader = quick_xml::reader::Reader::from_str(xml);
        let mut open = vec![Element::default()];
        loop {
            let event = reader
                .read_event()
                .map_err(|e| OnvifError::Parse(e.to_string()))?;
            let closed = match event {
                Event::Start(e) => {
                    if open.len() > MAX_DEPTH {
                        return Err(OnvifError::Parse("nested too deeply".to_string()));
                    }
                    open.push(Element::new(&e));
                    None
                }
                Event::Empty(e) => Some(Element::new(&e)),
                Event::End(_) if open.len() > 1 => open.pop(),
                Event::Eof => {
                    return match open.pop() {
                        Some(document) if open.is_empty() => Ok(document),
                        _ => Err(OnvifError::Parse("the response is cut short".to_string())),
                    }
                }
                other => {
                    if let Some(e) = open.last_mut() {
                        match other {
                            Event::Text(t) => e.text.push_str(&text_content(&t)),
                            Event::CData(t) => e.text.push_str(&t),
                            Event::GeneralRef(r) => e.text.push_str(&general_ref_content(&r)),
                            _ => {}
                        }
                    }
                    None
                }
            };
            if let (Some(child), Some(parent)) = (closed, open.last_mut()) {
                parent.children.push(child);
            }
        }
    }

    fn new(tag: &BytesStart<'_>) -> Self {
        Self {
            name: tag.local_name().as_ref().to_string(),
            attributes: tag
                .attributes()
                .flatten()
                .map(|a| {
                    let value = a.normalized_value(quick_xml::XmlVersion::Implicit1_0);
                    (
                        a.key.local_name().as_ref().to_string(),
                        value.unwrap_or_default().into_owned(),
                    )
                })
                .collect(),
            ..Default::default()
        }
    }

    pub fn attribute(&self, name: &str) -> Option<&str> {
        let found = self.attributes.iter().find(|(n, _)| n == name);
        found.map(|(_, v)| v.as_str())
    }

    pub fn child(&self, name: &str) -> Option<&Element> {
        self.children.iter().find(|c| c.name == name)
    }

    pub fn children<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Element> {
        self.children.iter().filter(move |c| c.name == name)
    }

    /// The first element of this name at any depth.
    pub fn find(&self, name: &str) -> Option<&Element> {
        self.children.iter().find_map(|c| {
            if c.name == name {
                Some(c)
            } else {
                c.find(name)
            }
        })
    }

    /// The element's own text, `None` when there is none.
    pub fn text(&self) -> Option<&str> {
        Some(self.text.trim()).filter(|t| !t.is_empty())
    }

    /// The text of a direct child.
    pub fn text_of(&self, name: &str) -> Option<&str> {
        self.child(name)?.text()
    }

    /// The text of a direct child as a number.
    pub fn number_of<T: std::str::FromStr>(&self, name: &str) -> Option<T> {
        self.text_of(name)?.parse().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_text_attributes_and_children() {
        let doc = Element::parse(
            r#"<a:Root xmlns:a="urn:a"><a:One token="x&amp;y"/><Two> b&amp;<![CDATA[c]]> </Two></a:Root>"#,
        )
        .unwrap();
        let root = doc.child("Root").unwrap();
        assert_eq!(root.child("One").unwrap().attribute("token"), Some("x&y"));
        assert_eq!(root.text_of("Two"), Some("b&c"));
        assert_eq!(doc.find("One").unwrap().text(), None);
    }

    /// The reply comes from whatever is at the address: it must not be able to
    /// run the server out of stack.
    #[test]
    fn refuses_deep_and_broken_documents() {
        assert!(Element::parse(&"<a>".repeat(200_000)).is_err());
        assert!(Element::parse("<a><b></a>").is_err());
        assert!(Element::parse("<a><b/>").is_err());
        assert!(Element::parse("</a>").is_err());
    }
}
