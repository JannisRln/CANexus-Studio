//! References are local unless a unique DIAG-LAYER-CONTAINER is explicitly named.
use super::{child, value, Node};
use std::collections::{BTreeMap, HashMap};

type Element<'a> = Node<'a, 'a>;

#[derive(Default)]
pub(super) struct Index<'a> {
    docs: BTreeMap<&'a str, Option<Element<'a>>>,
    ids: HashMap<Element<'a>, BTreeMap<&'a str, Element<'a>>>,
}

impl<'a> Index<'a> {
    pub fn add(&mut self, root: Element<'a>, source: &str) -> Result<(), String> {
        if !root.has_tag_name("ODX") {
            return Err(format!("{source}: expected ODX root"));
        }
        if let Some(name) = child(root, "DIAG-LAYER-CONTAINER").and_then(|n| value(n, "SHORT-NAME"))
        {
            self.docs
                .entry(name)
                .and_modify(|slot| *slot = None)
                .or_insert(Some(root));
        }
        let mut ids = BTreeMap::new();
        for element in root.descendants().filter(Node::is_element) {
            if let Some(id) = element.attribute("ID") {
                if id.is_empty() || ids.insert(id, element).is_some() {
                    return Err(format!("{source}: empty or duplicate ID"));
                }
            }
        }
        self.ids.insert(root, ids);
        Ok(())
    }

    pub fn resolve(&self, node: Element<'a>) -> Option<Element<'a>> {
        let root = match node.attribute("DOCREF") {
            Some(name) if matches!(node.attribute("DOCTYPE"), None | Some("CONTAINER")) => {
                self.docs.get(name).copied().flatten()?
            }
            Some(_) => return None,
            None => node.document().root_element(),
        };
        self.ids.get(&root)?.get(node.attribute("ID-REF")?).copied()
    }
}

pub(super) fn layer(n: Element<'_>) -> bool {
    matches!(
        n.tag_name().name(),
        "PROTOCOL" | "FUNCTIONAL-GROUP" | "BASE-VARIANT" | "ECU-VARIANT" | "ECU-SHARED-DATA"
    )
}

type Services<'a> = BTreeMap<&'a str, Option<Element<'a>>>;

impl<'a> Index<'a> {
    /// Local names override inherited definitions. Conflicting parents require
    /// an explicit local override. A shared ancestor contributes only once.
    pub fn services(
        &self,
        node: Element<'a>,
        path: &mut Vec<Element<'a>>,
        budget: &mut usize,
    ) -> Result<Services<'a>, &'static str> {
        if path.len() >= 32 || path.contains(&node) {
            return Err("Cyclic or too deep inheritance");
        }
        *budget = budget.checked_sub(1).ok_or("Inheritance limit reached")?;
        path.push(node);
        let mut result = Services::new();
        if let Some(parents) = child(node, "PARENT-REFS") {
            for link in parents.children().filter(Node::is_element) {
                if !link.has_tag_name("PARENT-REF") {
                    return Err("Unsupported parent reference");
                }
                let parent = self
                    .resolve(link)
                    .filter(|n| layer(*n))
                    .ok_or("Missing or ambiguous parent layer")?;
                let mut inherited = self.services(parent, path, budget)?;
                if let Some(excluded) = child(link, "NOT-INHERITED-DIAG-COMMS") {
                    for item in excluded.children().filter(Node::is_element) {
                        let name = child(item, "DIAG-COMM-SNREF")
                            .and_then(|n| n.attribute("SHORT-NAME"))
                            .ok_or("Unsupported service exclusion")?;
                        inherited.remove(name);
                    }
                }
                for (name, service) in inherited {
                    result
                        .entry(name)
                        .and_modify(|previous| {
                            if *previous != service {
                                *previous = None
                            }
                        })
                        .or_insert(service);
                }
            }
        }
        let mut local = Services::new();
        if let Some(comms) = child(node, "DIAG-COMMS") {
            for item in comms.children().filter(Node::is_element) {
                *budget = budget.checked_sub(1).ok_or("Inheritance limit reached")?;
                let service = if item.has_tag_name("DIAG-COMM-REF") {
                    self.resolve(item)
                        .ok_or("Missing or ambiguous service reference")?
                } else {
                    item
                };
                let name = value(service, "SHORT-NAME").ok_or("Invalid service name")?;
                if local.insert(name, Some(service)).is_some() {
                    local.insert(name, None);
                }
            }
        }
        result.extend(local);
        path.pop();
        Ok(result)
    }
}
