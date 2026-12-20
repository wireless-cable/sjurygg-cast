//! The play queue (REQ-CST-020, REQ-CST-021), folder order (REQ-FMI-004) and the media filter (REQ-FMI-002).

use std::cmp::Ordering;

/// Items in selection order with a current position.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Queue<T> {
    items: Vec<T>,
    current: usize,
}

impl<T> Default for Queue<T> {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            current: 0,
        }
    }
}

impl<T> Queue<T> {
    /// A queue in the given order. The first item is current.
    pub fn new(items: Vec<T>) -> Self {
        Self { items, current: 0 }
    }

    /// "Add to the queue": adds the items at the end. The current item does not change.
    pub fn append(&mut self, items: Vec<T>) {
        self.items.extend(items);
    }

    /// "Replace and play now": the new items replace the queue. The first new item is current.
    pub fn replace(&mut self, items: Vec<T>) {
        *self = Self::new(items);
    }

    pub fn current(&self) -> Option<&T> {
        self.items.get(self.current)
    }

    /// Index of the current item, or `None` when the queue is empty.
    pub fn current_index(&self) -> Option<usize> {
        (self.current < self.items.len()).then_some(self.current)
    }

    pub fn has_next(&self) -> bool {
        self.current + 1 < self.items.len()
    }

    /// Moves to the next item and returns it. At the last item it returns `None` and does not move.
    pub fn go_next(&mut self) -> Option<&T> {
        if !self.has_next() {
            return None;
        }
        self.current += 1;
        self.current()
    }

    /// Moves to the previous item and returns it. At the first item it returns `None` and does not move.
    pub fn go_previous(&mut self) -> Option<&T> {
        if self.current == 0 || self.items.is_empty() {
            return None;
        }
        self.current -= 1;
        self.current()
    }

    /// Makes item `i` current. Without such an item, nothing changes.
    pub fn set_current(&mut self, i: usize) {
        if i < self.items.len() {
            self.current = i;
        }
    }

    pub fn items(&self) -> &[T] {
        &self.items
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

/// Natural order: digit runs compare as numbers, letters compare without case. `ep2` < `ep10`.
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (mut x, mut y) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (x.peek().copied(), y.peek().copied()) {
            (None, None) => return a.cmp(b), // equal without case and zeros: stable tie-break
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(c), Some(d)) if c.is_ascii_digit() && d.is_ascii_digit() => {
                let n: String = std::iter::from_fn(|| x.next_if(char::is_ascii_digit)).collect();
                let m: String = std::iter::from_fn(|| y.next_if(char::is_ascii_digit)).collect();
                let (n, m) = (n.trim_start_matches('0'), m.trim_start_matches('0'));
                let ord = n.len().cmp(&m.len()).then_with(|| n.cmp(m));
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            (Some(c), Some(d)) => {
                let ord = c.to_lowercase().cmp(d.to_lowercase());
                if ord != Ordering::Equal {
                    return ord;
                }
                x.next();
                y.next();
            }
        }
    }
}

/// Sorts the file names of one folder in natural order (REQ-FMI-004). The caller lists the folder, without subfolders.
pub fn sort_folder(names: &mut [String]) {
    names.sort_by(|a, b| natural_cmp(a, b));
}

/// True for a video, audio or image MIME type.
pub fn is_media_mime(mime: &str) -> bool {
    ["video/", "audio/", "image/"]
        .iter()
        .any(|p| mime.starts_with(p))
}

/// Keeps the media items in their order and returns how many items were skipped (REQ-FMI-002).
pub fn filter_media<T>(items: Vec<T>, mime_of: impl Fn(&T) -> &str) -> (Vec<T>, usize) {
    let total = items.len();
    let kept: Vec<T> = items
        .into_iter()
        .filter(|i| is_media_mime(mime_of(i)))
        .collect();
    let skipped = total - kept.len();
    (kept, skipped)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ut_cst_020_selection_order_next_previous() {
        let mut q = Queue::new(vec!["c", "a", "b"]);
        assert_eq!(q.current(), Some(&"c"));
        assert_eq!(q.current_index(), Some(0));
        assert_eq!(q.go_previous(), None);
        assert_eq!(q.go_next(), Some(&"a"));
        assert_eq!(q.go_next(), Some(&"b"));
        assert!(!q.has_next());
        assert_eq!(q.go_next(), None);
        assert_eq!(q.current_index(), Some(2));
        assert_eq!(q.go_previous(), Some(&"a"));
        q.set_current(2);
        assert_eq!(q.current(), Some(&"b"));
        q.set_current(3);
        assert_eq!(q.current_index(), Some(2));
    }

    #[test]
    fn ut_cst_020_empty_queue() {
        let mut q: Queue<u8> = Queue::default();
        assert_eq!(q.current(), None);
        assert_eq!(q.current_index(), None);
        assert_eq!(q.go_next(), None);
        assert_eq!(q.go_previous(), None);
        assert!(q.is_empty());
    }

    #[test]
    fn ut_cst_021_append_keeps_current() {
        let mut q = Queue::new(vec![1, 2]);
        q.go_next();
        q.append(vec![3, 4]);
        assert_eq!(q.items(), &[1, 2, 3, 4]);
        assert_eq!(q.current(), Some(&2));
        let mut empty = Queue::default();
        empty.append(vec![7]);
        assert_eq!(empty.current(), Some(&7));
    }

    #[test]
    fn ut_cst_021_replace_starts_at_first_new_item() {
        let mut q = Queue::new(vec![1, 2, 3]);
        q.go_next();
        q.go_next();
        q.replace(vec![9, 8]);
        assert_eq!(q.items(), &[9, 8]);
        assert_eq!(q.current_index(), Some(0));
        assert_eq!(q.len(), 2);
    }

    #[test]
    fn ut_fmi_004_natural_order() {
        let mut names: Vec<String> = [
            "ep10.mkv",
            "Ep2.mkv",
            "ep1.mkv",
            "ep02b.mkv",
            "a.mkv",
            "ep2.mkv",
        ]
        .map(String::from)
        .to_vec();
        sort_folder(&mut names);
        assert_eq!(
            names,
            [
                "a.mkv",
                "ep1.mkv",
                "Ep2.mkv",
                "ep2.mkv",
                "ep02b.mkv",
                "ep10.mkv"
            ]
        );
        assert_eq!(natural_cmp("ep2", "ep10"), Ordering::Less);
        assert_eq!(
            natural_cmp("x99999999999999999999999", "x100000000000000000000000"),
            Ordering::Less
        );
    }

    #[test]
    fn ut_fmi_002_media_filter_counts_skipped() {
        let items = vec![
            ("a.mkv", "video/x-matroska"),
            ("b.txt", "text/plain"),
            ("c.jpg", "image/jpeg"),
            ("d.pdf", "application/pdf"),
            ("e.flac", "audio/flac"),
        ];
        let (kept, skipped) = filter_media(items, |i| i.1);
        assert_eq!(
            kept.iter().map(|i| i.0).collect::<Vec<_>>(),
            ["a.mkv", "c.jpg", "e.flac"]
        );
        assert_eq!(skipped, 2);
        let (kept, skipped) = filter_media(vec!["text/plain"], |m| m);
        assert!(kept.is_empty());
        assert_eq!(skipped, 1);
    }
}
