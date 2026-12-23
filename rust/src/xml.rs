//! A small tree for the slicer's metadata files. Callers limit the size before parsing.
use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader;

#[derive(Default, Debug)]
pub struct Node {
    pub name: String,
    attributes: Vec<(String, String)>,
    children: Vec<Node>,
}

pub fn local_name(name: &str) -> &str {
    name.rsplit(':').next().unwrap_or(name)
}

impl Node {
    pub fn attribute(&self, name: &str) -> Option<&str> {
        self.attributes.iter().find(|(key, _)| key == name).map(|(_, value)| value.as_str())
    }
    pub fn children<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Node> {
        self.children.iter().filter(move |child| child.name == name)
    }
    /// The value of `<metadata key="..." value="..."/>`.
    pub fn metadata(&self, key: &str) -> Option<&str> {
        self.children("metadata").find(|m| m.attribute("key") == Some(key))?.attribute("value")
    }
}

fn open(tag: &BytesStart<'_>) -> Option<Node> {
    let mut attributes = Vec::new();
    for attribute in tag.attributes() {
        let attribute = attribute.ok()?;
        let key = local_name(attribute.key.as_ref()).to_string();
        attributes.push((key, attribute.value.trim().to_string()));
    }
    let name = local_name(tag.name().as_ref()).to_string();
    Some(Node { name, attributes, children: Vec::new() })
}

/// Returns the root element, or None for anything malformed or containing a DOCTYPE.
pub fn parse(text: &str) -> Option<Node> {
    let mut reader = Reader::from_str(text);
    let mut stack: Vec<Node> = Vec::new();
    let mut root = None;
    loop {
        let closed = match reader.read_event().ok()? {
            Event::Start(tag) => {
                stack.push(open(&tag)?);
                if stack.len() > 32 {
                    return None;
                }
                continue;
            }
            Event::Empty(tag) => open(&tag)?,
            Event::End(_) => stack.pop()?,
            Event::DocType(_) => return None,
            Event::Eof => return root.filter(|_| stack.is_empty()),
            _ => continue,
        };
        match stack.last_mut() {
            Some(parent) => parent.children.push(closed),
            None if root.is_none() => root = Some(closed),
            None => return None,
        }
    }
}
