//! Rows behind pointers.
//!
//! The type of a pointer says which values are behind it, so they can be
//! chosen without the ECU. The signal engine lists what has a fixed address
//! and is not changed by this: rows behind pointers are made when a pointer
//! is opened, because a list that refers to itself never ends. Their numbers
//! follow those of the engine and, like them, are valid only for this index.

use std::collections::{BTreeMap, HashMap};

use canexus_core::xcp::{
    dwarf::{Fact, Kind},
    metadata::{is_plain, pointee, resolve_path, target_types, Opaque, Resolved, TargetType},
};

use super::{
    super::{scalar_facts, Selection, Step},
    parse_elements, too_many, Index, Row, TypeCategory, Values,
};

/// Numbers from here on are rows behind pointers.
const FIRST: usize = 1 << (usize::BITS - 2);
/// Elements of one array that are listed. Others can be chosen by number.
const MAX_ELEMENTS: u64 = 64;
/// Most rows of one index.
const MAX_ROWS: usize = 100_000;
/// Bounds the walk through structures without measurable members.
const MAX_VISITED: usize = 4096;

/// Types to read a pointer as, by the pointer's row.
pub(in super::super) type Casts = BTreeMap<usize, String>;

/// Whether a row number belongs to a value behind a pointer.
pub(in super::super) const fn is_behind(id: usize) -> bool {
    id >= FIRST
}

#[derive(Clone)]
struct Node {
    parent: usize,
    depth: usize,
    /// Levels below the pointer that the engine lists.
    level: usize,
    leaf: String,
    selection: Selection,
}

#[derive(Default)]
pub(super) struct Nodes {
    list: Vec<Node>,
    known: HashMap<(usize, Vec<Step>), usize>,
}

impl Index {
    fn node(&self, id: usize) -> Option<Node> {
        let nodes = self.behind.lock().ok()?;
        nodes.list.get(id.checked_sub(FIRST)?).cloned()
    }

    /// Selection, depth and level of any row that has one.
    fn origin(&self, id: usize) -> Option<(Selection, usize, usize)> {
        if let Some(node) = self.node(id) {
            return Some((node.selection, node.depth, node.level));
        }
        let meta = self.signals().metadata(self.id(id)).ok()?;
        (!meta.local && !meta.expandable)
            .then(|| Selection::from_key(meta.selector?, None))?
            .map(|selection| (selection, meta.depth, 0))
    }

    /// Row of the value `steps` after `parent`, if such a selector is allowed.
    fn child(&self, parent: usize, steps: Vec<Step>, leaf: String) -> Option<usize> {
        let known = |nodes: &Nodes| nodes.known.get(&(parent, steps.clone())).copied();
        if let Some(id) = known(&*self.behind.lock().ok()?) {
            return Some(id);
        }
        let (selection, depth, level) = self.origin(parent)?;
        let mut key = selection.key();
        key.steps.extend(steps.iter().cloned());
        let selection = Selection::from_key(key, None)?;
        let mut nodes = self.behind.lock().ok()?;
        if let Some(id) = known(&nodes) {
            return Some(id);
        }
        if nodes.list.len() == MAX_ROWS {
            return None;
        }
        let id = FIRST + nodes.list.len();
        nodes.list.push(Node {
            parent,
            depth: depth + 1,
            level: level + 1,
            leaf,
            selection,
        });
        nodes.known.insert((parent, steps), id);
        Some(id)
    }

    /// The rows directly below a pointer, seen as `cast`, or below a
    /// structure or array behind one.
    pub(in super::super) fn below(&self, id: usize, cast: Option<&str>) -> Vec<usize> {
        let Some((selection, ..)) = self.origin(id) else {
            return Vec::new();
        };
        let catalog = self.catalog.borrow_dependent();
        let mut key = selection.key();
        let Ok(path) = resolve_path(catalog, &key) else {
            return Vec::new();
        };
        match path.value.ty().kind {
            Kind::Pointer => {
                let target = Step::Target {
                    as_type: cast.map(str::to_owned),
                };
                key.steps.push(target.clone());
                let Ok(path) = resolve_path(catalog, &key) else {
                    return Vec::new();
                };
                if aggregate(&path.value) {
                    self.members(id, &path.value, &[target])
                } else {
                    // A structure shows its members; anything else is one
                    // value or array without a name.
                    let leaf = format!("*{}", self.leaf(id));
                    self.child(id, vec![target], leaf).into_iter().collect()
                }
            }
            Kind::Array => {
                let Ok(extents) = catalog.array_extents(path.value.ty().id) else {
                    return Vec::new();
                };
                let count = extents.iter().product::<u64>().min(MAX_ELEMENTS);
                (0..count)
                    .filter_map(|flat| self.element(id, position(flat, &extents)))
                    .collect()
            }
            _ if aggregate(&path.value) => self.members(id, &path.value, &[]),
            _ => Vec::new(),
        }
    }

    fn members(&self, id: usize, object: &Resolved<'_, '_>, before: &[Step]) -> Vec<usize> {
        self.catalog
            .borrow_dependent()
            .children(object.ty().id)
            .filter(|node| node.kind == Kind::Member)
            // Selectors go by name, so members without one are left out, as
            // in structures with a fixed address.
            .filter_map(|node| std::str::from_utf8(node.name?).ok())
            .filter_map(|name| {
                let member = Step::Member { name: name.into() };
                let steps = before.iter().cloned().chain([member]).collect();
                self.child(id, steps, name.to_owned())
            })
            .collect()
    }

    fn element(&self, id: usize, ordinals: Vec<u64>) -> Option<usize> {
        let leaf = ordinals.iter().map(|index| format!("[{index}]")).collect();
        self.child(id, vec![Step::Element { ordinals }], leaf)
    }

    fn leaf(&self, id: usize) -> String {
        self.node(id).map(|node| node.leaf).unwrap_or_else(|| {
            self.signals()
                .metadata(self.id(id))
                .map(|meta| meta.leaf().to_owned())
                .unwrap_or_default()
        })
    }

    /// Whether the pointer in a row can be followed; `None` for other rows.
    pub(super) fn pointer(&self, selection: &Selection) -> Option<Result<(), Opaque>> {
        let catalog = self.catalog.borrow_dependent();
        let path = resolve_path(catalog, &selection.key()).ok()?;
        is_plain(catalog, path.value.selected_type())
            .then(|| pointee(catalog, path.value.ty()).map(|_| ()))
    }

    /// Row of a value behind a pointer.
    pub(super) fn behind_row(&self, id: usize) -> Option<Row> {
        let node = self.node(id)?;
        let catalog = self.catalog.borrow_dependent();
        let path = resolve_path(catalog, &node.selection.key());
        let pointer = self.pointer(&node.selection);
        let node_type = path.as_ref().ok().map(|path| path.value.ty());
        let (ty, expandable, facts) = match &path {
            Ok(path) => {
                let within = aggregate(&path.value) || path.value.ty().kind == Kind::Array;
                (
                    catalog.type_label(Fact::Value(path.value.selected_type())),
                    within || matches!(pointer, Some(Ok(()))),
                    if within {
                        Err("Expand this entry and choose one of its values".into())
                    } else {
                        scalar_facts(catalog, &node.selection)
                    },
                )
            }
            Err(_) => (
                String::new(),
                false,
                Err("Members with a special layout cannot be measured".into()),
            ),
        };
        Some(Row {
            name: node.selection.label(),
            concrete_path: None,
            leaf: node.leaf,
            ty: match &facts {
                Ok(facts) => facts.typed(ty),
                Err(_) => ty,
            },
            category: Some(node_type.map_or_else(Default::default, TypeCategory::of)),
            bytes: node_type.and_then(|ty| catalog.type_byte_size(ty.id).ok()),
            address: String::new(),
            selection: Some(node.selection),
            facts,
            depth: node.depth,
            expandable,
            pointer,
            level: node.level,
        })
    }

    /// Shows a pointer row as leading to another type.
    pub(super) fn cast(&self, row: &mut Row, cast: &str) {
        let Some(selection) = row.selection.as_ref().filter(|_| row.pointer.is_some()) else {
            return;
        };
        let mut key = selection.key();
        key.steps.push(Step::Target {
            as_type: Some(cast.to_owned()),
        });
        row.expandable = resolve_path(self.catalog.borrow_dependent(), &key).is_ok();
        row.ty = format!("{} as {cast} *", row.ty);
    }

    /// Parents of a row up to the pointer that the engine lists, nearest
    /// first; empty for every other row.
    pub(super) fn behind_ancestors(&self, id: usize) -> Vec<usize> {
        std::iter::successors(self.node(id), |node| self.node(node.parent))
            .map(|node| node.parent)
            .collect()
    }

    /// Lengths of the array in a row behind a pointer.
    pub(super) fn behind_dimensions(&self, id: usize) -> Vec<u64> {
        let extents = || {
            let catalog = self.catalog.borrow_dependent();
            let path = resolve_path(catalog, &self.node(id)?.selection.key()).ok()?;
            catalog.array_extents(path.value.ty().id).ok()
        };
        extents().unwrap_or_default()
    }

    /// [`Index::values`] of a pointer or of a row behind one; `None` for
    /// every other row. Pointers inside a structure are left out: only the
    /// user decides which ones to follow.
    pub(super) fn behind_values(
        &self,
        id: usize,
        elements: &[String],
        limit: usize,
    ) -> Option<Result<Values, String>> {
        let (selection, _, level) = self.origin(id)?;
        let pointer = self.pointer(&selection).is_some();
        if level == 0 && !pointer {
            return None;
        }
        let mut values = Values::default();
        let start = if pointer {
            self.add_value(id, &mut values)
        } else {
            self.chosen(id, elements, limit).and_then(|open| {
                let mut visited = 0;
                self.collect(open, &mut values, limit, &mut visited)
            })
        };
        Some(start.and_then(|()| {
            if values.rows.is_empty() {
                Err("Nothing measurable here (unsupported type)".into())
            } else {
                Ok(values)
            }
        }))
    }

    /// The row itself, or the chosen elements of an array.
    fn chosen(&self, id: usize, elements: &[String], limit: usize) -> Result<Vec<usize>, String> {
        let dimensions = self.behind_dimensions(id);
        if dimensions.len() != elements.len() {
            return Err("Choose the array elements".into());
        }
        if dimensions.is_empty() {
            return Ok(vec![id]);
        }
        let mut positions = vec![Vec::new()];
        for (text, &length) in elements.iter().zip(&dimensions) {
            let chosen = parse_elements(text, length, limit)?;
            if positions.len() * chosen.len() > limit {
                return Err(too_many(limit));
            }
            positions = positions
                .iter()
                .flat_map(|before| {
                    chosen
                        .iter()
                        .map(move |&at| before.iter().copied().chain([at]).collect())
                })
                .collect();
        }
        Ok(positions
            .into_iter()
            .filter_map(|position| self.element(id, position))
            .collect())
    }

    fn collect(
        &self,
        rows: Vec<usize>,
        values: &mut Values,
        limit: usize,
        visited: &mut usize,
    ) -> Result<(), String> {
        for id in rows {
            *visited += 1;
            if *visited > MAX_VISITED || values.rows.len() > limit {
                return Err(too_many(limit));
            }
            let Some(row) = self.behind_row(id) else {
                continue;
            };
            let dimensions = self.behind_dimensions(id);
            if row.pointer.is_some() {
                values.skipped += 1;
            } else if !dimensions.is_empty() {
                let all = vec!["*".to_owned(); dimensions.len()];
                self.collect(self.chosen(id, &all, limit)?, values, limit, visited)?;
            } else if row.expandable {
                self.collect(self.below(id, None), values, limit, visited)?;
            } else if row.facts.is_ok() {
                self.add_value(id, values)?;
            } else {
                values.skipped += 1;
            }
        }
        if values.rows.len() > limit {
            return Err(too_many(limit));
        }
        Ok(())
    }

    fn add_value(&self, id: usize, values: &mut Values) -> Result<(), String> {
        let (selection, ..) = self.origin(id).ok_or("Unknown variable")?;
        values.rows.push(id);
        values.paths.push(selection.label());
        Ok(())
    }

    /// Adds the rows below an opened pointer in display order. Returns
    /// `false` if not all of them fit.
    pub(super) fn opened(
        &self,
        id: usize,
        view: &super::View,
        room: &mut usize,
        rows: &mut Vec<usize>,
    ) -> bool {
        if !view.expanded.contains(&id) {
            return true;
        }
        let cast = view.casts.get(&id).map(String::as_str);
        for child in self.below(id, cast) {
            let Some(left) = room.checked_sub(1) else {
                return false;
            };
            *room = left;
            rows.push(child);
            if !self.opened(child, view, room, rows) {
                return false;
            }
        }
        true
    }

    /// Structures that a pointer can be read as and that contain `search`,
    /// those that begin with its declared type first.
    pub(in super::super) fn target_types(
        &self,
        id: usize,
        search: &str,
        limit: usize,
    ) -> Vec<TargetType> {
        let catalog = self.catalog.borrow_dependent();
        let search = search.trim().to_lowercase();
        self.origin(id)
            .and_then(|(selection, ..)| resolve_path(catalog, &selection.key()).ok())
            .map(|path| {
                let matches = |name: &str| name.to_lowercase().contains(&search);
                target_types(catalog, path.value.selected_type(), matches, limit)
            })
            .unwrap_or_default()
    }
}

fn aggregate(object: &Resolved<'_, '_>) -> bool {
    matches!(
        object.ty().kind,
        Kind::Structure | Kind::Class | Kind::Union
    )
}

/// Index of an element in every dimension; the last one runs fastest.
fn position(mut flat: u64, extents: &[u64]) -> Vec<u64> {
    let mut position: Vec<_> = extents
        .iter()
        .rev()
        .map(|&extent| {
            let at = flat % extent;
            flat /= extent;
            at
        })
        .collect();
    position.reverse();
    position
}

#[cfg(test)]
mod tests {
    use canexus_signal_engine::fixture::{encoding, Fixture, Ty};

    use super::{super::*, is_behind};

    fn write_project(dir: &std::path::Path, elf: &[u8]) -> LoadedProject {
        let manifest = dir.join("canexus.toml");
        std::fs::write(
            &manifest,
            "schema_version = 1\n[project]\nname = \"ecu\"\n[resources]\nelf = [\"firmware.elf\"]\n",
        )
        .unwrap();
        std::fs::write(dir.join("firmware.elf"), elf).unwrap();
        canexus_project::load(&manifest).unwrap()
    }

    struct Browser {
        project: LoadedProject,
        view: View,
        filter: &'static str,
        cache: Option<Arc<Index>>,
        _dir: tempfile::TempDir,
    }

    impl Browser {
        fn new(elf: &[u8]) -> Self {
            let dir = tempfile::tempdir().unwrap();
            Self {
                project: write_project(dir.path(), elf),
                view: View::default(),
                filter: "",
                cache: None,
                _dir: dir,
            }
        }

        fn page(&mut self) -> Page {
            let request = Request {
                artifact: "firmware.elf".into(),
                filter: self.filter.into(),
                view: self.view.clone(),
                offset: 0,
                limit: crate::project_pages::xcp::symbol_index::WINDOW,
                around: None,
                selected: Vec::new(),
            };
            let page = inspect(
                Some(&self.project),
                request,
                self.cache.clone(),
                &Progress::default(),
            )
            .unwrap();
            self.cache = Some(Arc::clone(&page.index));
            page
        }

        fn id(&mut self, name: &str) -> usize {
            let page = self.page();
            let found = page.candidates.iter().find(|c| c.name == name);
            found.unwrap_or_else(|| panic!("no {name}")).id
        }

        fn open(&mut self, name: &str) {
            let id = self.id(name);
            self.view.expanded.insert(id);
        }

        /// Names listed directly after the row `name`, down to its level.
        fn below(&mut self, name: &str) -> Vec<String> {
            let page = self.page();
            let at = page.candidates.iter().position(|c| c.name == name).unwrap();
            let depth = page.rows[page.candidates[at].id].depth;
            page.candidates[at + 1..]
                .iter()
                .take_while(|c| page.rows[c.id].depth > depth)
                .map(|c| c.name.clone())
                .collect()
        }

        fn values(&mut self, name: &str, elements: &[&str]) -> Result<Values, String> {
            let id = self.id(name);
            let elements: Vec<_> = elements.iter().map(|e| (*e).to_owned()).collect();
            self.page().index.values(id, false, &elements, 32)
        }
    }

    static DEMO: &[u8] = include_bytes!("../../../../assets/demo-firmware/demo_ecu.elf");

    #[test]
    fn an_opened_pointer_lists_what_it_leads_to() {
        for (filter, tree) in [("", true), ("fault_list", false)] {
            let mut demo = Browser::new(DEMO);
            demo.filter = filter;
            let page = demo.page();
            assert_eq!(page.request.view.tree(filter), tree);
            let id = demo.id("fault_list");
            assert!(page.rows[id].expandable && page.rows[id].facts.is_ok());
            assert!(demo.below("fault_list").is_empty(), "closed until opened");
            let total = page.total;

            demo.open("fault_list");
            let fields = [
                "fault_list->code",
                "fault_list->count",
                "fault_list->active",
                "fault_list->severity",
                "fault_list->value",
                "fault_list->next",
            ];
            assert_eq!(demo.below("fault_list"), fields);
            demo.open("fault_list->next");
            demo.open("fault_list->next->next");
            let all = demo.below("fault_list");
            assert_eq!(all.len(), 18);
            assert!(all.contains(&"fault_list->next->next->value".to_owned()));
            let page = demo.page();
            assert_eq!(page.total, total, "pages count only the firmware's rows");
            let id = demo.id("fault_list->next->value");
            assert!(is_behind(id));
            let row = &page.rows[id];
            assert_eq!((row.leaf.as_str(), row.level), ("value", 2));
            assert!(!row.facts.as_ref().unwrap().read_only);
            assert!(row.address.is_empty());
            // The way back to the firmware's own rows.
            let ancestors = page.index.ancestors(id);
            assert_eq!(ancestors.len(), 2);
            assert_eq!(page.rows[ancestors[1]].name, "fault_list");
            // Bitfields are measured, but never written.
            let severity = &page.rows[demo.id("fault_list->severity")];
            assert!(severity.facts.as_ref().unwrap().read_only);
            assert!(severity.ty.contains(" : "), "{}", severity.ty);
        }
    }

    #[test]
    fn values_behind_pointers_are_complete_selections() {
        let mut demo = Browser::new(DEMO);
        demo.open("fault_list");
        demo.open("knock_map");
        // The pointer itself, not what it leads to.
        assert_eq!(
            demo.values("fault_list", &[]).unwrap().paths,
            ["fault_list"]
        );
        for name in ["fault_list->value", "fault_list->severity", "*knock_map"] {
            let values = demo.values(name, &[]).unwrap();
            assert_eq!(values.paths, [name]);
            let row = demo.page().index.row(values.rows[0]).unwrap();
            let selection = row.selection.unwrap();
            let facts = demo.page().index.validate(&selection).unwrap();
            // The saved form keeps the way and its layout.
            let saved = Selection {
                expected: Some(facts),
                ..selection
            };
            let text = serde_json::to_string(&saved).unwrap();
            let loaded: Selection = serde_json::from_str(&text).unwrap();
            assert_eq!(loaded, saved);
            demo.page().index.validate(&loaded).unwrap();
        }
        // A function has no values.
        let hook = demo.id("idle_hook");
        assert!(!demo.page().rows[hook].expandable);
    }

    #[test]
    fn the_compiler_of_the_firmware_is_named() {
        let mut demo = Browser::new(DEMO);
        let voltage = demo.id("battery_voltage_v");
        let index = std::sync::Arc::clone(&demo.page().index);
        assert_eq!(
            index.toolchain,
            [
                "TriCore · 32 bit · little endian",
                "Clang 18.1.3 · DWARF 2 · 1 unit"
            ]
        );
        assert!(index.findings.is_empty());
        let row = index.row(voltage).unwrap();
        assert_eq!(
            index.compiler_of(&row.selection.unwrap()).as_deref(),
            Some("Clang 18.1.3")
        );
        let long = format!("Example compiler {} · DWARF 4 · 7 units", "é".repeat(900));
        let short = super::super::shortened(long);
        assert!(short.starts_with("Example compiler é") && short.ends_with("· 7 units"));
        assert_eq!(short.chars().count(), 143);
    }

    /// `root` points to `base`; `derived` begins with a `base`.
    fn derived() -> Vec<u8> {
        let mut f = Fixture::default();
        let word = f.base("u32", 4, encoding::UNSIGNED);
        let base = f.record("base", &[("kind", word)]);
        let table = f.array(word, &[3, 100]);
        let inner = f.record("inner", &[("a", word), ("b", word)]);
        let link = f.add(Ty::Pointer(base));
        let derived = f.record(
            "derived",
            &[
                ("base", base),
                ("link", link),
                ("inner", inner),
                ("table", table),
            ],
        );
        let pointer = f.add(Ty::Pointer(base));
        let unit = f.unit("a.c");
        f.variable(unit, "root", pointer, Some(0x1000));
        f.variable(unit, "object", derived, Some(0x2000));
        f.elf()
    }

    #[test]
    fn a_pointer_shows_the_fields_of_the_chosen_type() {
        let mut browser = Browser::new(&derived());
        browser.open("root");
        assert_eq!(browser.below("root"), ["root->kind"]);
        let id = browser.id("root");
        let types = browser.page().index.target_types(id, "DER", 10);
        assert_eq!(types.len(), 1);
        assert!(types[0].derived && types[0].name == "derived");

        browser.view.casts.insert(id, "derived".into());
        let below = browser.below("root");
        let expected =
            ["base", "link", "inner", "table"].map(|n| format!("((derived *)root)->{n}"));
        assert_eq!(below, expected);
        assert!(browser.page().rows[id].ty.ends_with("as derived *"));
        assert_eq!(
            browser.values(&expected[2], &[]).unwrap().paths,
            ["((derived *)root)->inner.a", "((derived *)root)->inner.b"]
        );
        // Elements are chosen by number, also beyond the listed ones.
        assert_eq!(
            browser.values(&expected[3], &["2", "98-99"]).unwrap().paths,
            [
                "((derived *)root)->table[2][98]",
                "((derived *)root)->table[2][99]"
            ]
        );
        assert!(browser.values(&expected[3], &["*", "*"]).is_err());
        browser.open(&expected[3]);
        assert_eq!(browser.below(&expected[3]).len(), 64);

        // A type that does not exist leads nowhere.
        browser.view.casts.insert(id, "missing".into());
        assert!(browser.below("root").is_empty());
        assert!(!browser.page().rows[id].expandable);
    }
}
