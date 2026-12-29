use super::*;

struct Random(u64);

impl Random {
    fn next(&mut self, limit: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((z ^ (z >> 31)) % limit as u64) as usize
    }
}

fn tabs(panels: &[u16], active: usize) -> Node<u16> {
    Node::Tabs {
        panels: panels.to_vec(),
        active,
    }
}

fn split(axis: SplitAxis, ratio: f32, first: Node<u16>, second: Node<u16>) -> Node<u16> {
    Node::Split {
        axis,
        size: SplitSize::Ratio(ratio),
        first: Box::new(first),
        second: Box::new(second),
    }
}

const X: SplitAxis = SplitAxis::Horizontal;
const Y: SplitAxis = SplitAxis::Vertical;

/// A character is 7 by 22 points; widgets need 28 characters by 8 lines, and
/// every fifth one more.
fn least(panel: &u16) -> Vec2 {
    if panel.is_multiple_of(5) {
        Vec2::new(48.0 * 7.0, 6.0 * 22.0)
    } else {
        Vec2::new(28.0 * 7.0, 8.0 * 22.0)
    }
}

const MEASURE: Measure<'static, u16> = Measure {
    least: &least,
    tabs: 28.0,
    gap: 4.0,
};

fn random_tree(random: &mut Random, count: u16) -> Node<u16> {
    let mut tree = tabs(&[0], 0);
    for panel in 1..count {
        let all = groups(&tree).len();
        let mut at = random.next(all);
        let kind = random.next(5);
        let ratio = (1 + random.next(9)) as f32 / 10.0;
        let axis = [X, Y][random.next(2)];
        let first = random.next(2) == 0;
        fn place(node: &mut Node<u16>, at: &mut usize, change: &mut dyn FnMut(&mut Node<u16>)) {
            match node {
                Node::Split { first, second, .. } => {
                    place(first, at, change);
                    place(second, at, change);
                }
                _ => {
                    if *at == 0 {
                        change(node);
                    }
                    *at = at.wrapping_sub(1);
                }
            }
        }
        place(&mut tree, &mut at, &mut |node| {
            if let (0, Node::Tabs { panels, active }) = (kind, &mut *node) {
                panels.push(panel);
                *active = panels.len() - 1;
                return;
            }
            let old = std::mem::replace(node, tabs(&[], 0));
            let new = tabs(&[panel], 0);
            *node = if first {
                split(axis, ratio, new, old)
            } else {
                split(axis, ratio, old, new)
            };
        });
    }
    tree
}

fn sorted(node: &Node<u16>) -> Vec<u16> {
    let mut all = panels(node);
    all.sort_unstable();
    all
}

const WINDOWS: [[f32; 2]; 5] = [
    [2560.0, 1300.0],
    [1260.0, 620.0],
    [1260.0 / 1.5, 620.0 / 1.5],
    [740.0, 300.0],
    [100.0, 60.0],
];

#[test]
fn every_group_has_room_and_the_full_layout_comes_back() {
    let mut random = Random(1);
    let mut folded = 0;
    for round in 0..2000 {
        let count = 1 + random.next(12) as u16;
        let tree = random_tree(&mut random, count);
        let window = WINDOWS[round % WINDOWS.len()];
        let size = Vec2::from(window);
        let fitted = MEASURE.fit(&tree, size, &[]);
        assert_eq!(sorted(&fitted.root), sorted(&tree));
        let need = MEASURE.need(&fitted.root);
        let alone = groups(&fitted.root).len() == 1;
        assert!(
            alone || need.x <= size.x + TOLERANCE && need.y <= size.y + TOLERANCE,
            "{tree:?} in {size}"
        );
        assert_eq!(fitted.unfold(&fitted.root), tree);
        if fitted.is_folded() {
            folded += 1;
        } else {
            assert_eq!(fitted.root, tree);
        }
        // A window with enough room shows the layout as it is.
        let whole = MEASURE.fit(&tree, MEASURE.need(&tree), &[]);
        assert_eq!(whole.root, tree);
    }
    assert!((800..1900).contains(&folded), "{folded}");
}

#[test]
fn a_change_in_the_adapted_view_changes_the_full_layout_only_there() {
    // 1 | (2 over 3), where 1 has no room beside the others.
    let tree = split(
        X,
        0.3,
        tabs(&[1], 0),
        split(Y, 0.5, tabs(&[2], 0), tabs(&[3], 0)),
    );
    let size = Vec2::new(300.0, 900.0);
    let fitted = MEASURE.fit(&tree, size, &[]);
    assert_eq!(
        fitted.root,
        split(Y, 0.5, tabs(&[1, 2], 1), tabs(&[3], 0)),
        "the smaller neighbour is a tab behind the larger one"
    );

    // Another front tab is no change of the layout.
    let front = split(Y, 0.5, tabs(&[1, 2], 0), tabs(&[3], 0));
    assert_eq!(fitted.unfold(&front), tree);
    assert_eq!(MEASURE.fit(&tree, size, &[1]).root, front);
    assert_eq!(MEASURE.fit(&tree, size, &[1, 2]).root, fitted.root);

    // A moved divider is moved in the full layout.
    let moved = split(Y, 0.7, tabs(&[1, 2], 1), tabs(&[3], 0));
    let expected = split(
        X,
        0.3,
        tabs(&[1], 0),
        split(Y, 0.7, tabs(&[2], 0), tabs(&[3], 0)),
    );
    assert_eq!(fitted.unfold(&moved), expected);

    // The tab that was dragged out stays where the user put it.
    let dragged = split(
        Y,
        0.5,
        tabs(&[2], 0),
        split(X, 0.5, tabs(&[3], 0), tabs(&[1], 0)),
    );
    assert_eq!(fitted.unfold(&dragged), dragged);

    // A widget dropped on the group joins the neighbour that stayed.
    let joined = tabs(&[1, 2, 3], 2);
    assert_eq!(
        fitted.unfold(&joined),
        split(X, 0.3, tabs(&[1], 0), tabs(&[2, 3], 1))
    );
}

#[test]
fn no_change_in_the_adapted_view_loses_a_widget() {
    let mut random = Random(7);
    for _ in 0..2000 {
        let count = 2 + random.next(10) as u16;
        let tree = random_tree(&mut random, count);
        let fitted = MEASURE.fit(&tree, Vec2::new(700.0, 500.0), &[]);
        // Move one widget of the shown tree beside or into another group.
        let all = panels(&fitted.root);
        let moved = all[random.next(all.len())];
        let rest: Vec<u16> = all.iter().copied().filter(|p| *p != moved).collect();
        let mut shown = pruned(&fitted.root, &rest).unwrap();
        let target = rest[random.next(rest.len())];
        let (path, _) = group_path(&shown, &|group: &[u16]| group.contains(&target)).unwrap();
        let place = node_at_mut(&mut shown, &path);
        if random.next(2) == 0 {
            if let Node::Tabs { panels, .. } = place {
                panels.push(moved);
            }
        } else {
            let old = std::mem::replace(place, empty());
            *place = split(X, 0.5, old, tabs(&[moved], 0));
        }
        let result = fitted.unfold(&shown);
        assert_eq!(sorted(&result), sorted(&tree));
        for (panels, active) in groups(&result) {
            assert!(active < panels.len());
        }
    }
}

/// Run with `--ignored --nocapture` in a release build.
#[test]
#[ignore = "measurement"]
fn time_to_adapt() {
    for count in [12, 64, 256] {
        let mut random = Random(3);
        let mut worst = std::time::Duration::ZERO;
        for _ in 0..20 {
            let tree = random_tree(&mut random, count);
            let start = std::time::Instant::now();
            let fitted = MEASURE.fit(&tree, Vec2::new(1260.0, 620.0), &[]);
            worst = worst.max(start.elapsed());
            assert_eq!(fitted.unfold(&fitted.root), tree);
        }
        println!("{count} widgets: at most {worst:?}");
    }
}
