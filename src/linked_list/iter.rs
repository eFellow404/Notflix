//! Forward, reverse, and link-aware iterators plus JSON/vector conversion helpers.

use super::node::{EpisodeJson, EpisodeNode, LinkedListJson};
use super::EpisodeLinkedList;

impl EpisodeLinkedList {
    /// Iterate over episodes in forward order from `head` to `tail`.
    pub fn iter(&self) -> impl ExactSizeIterator<Item = &EpisodeNode> {
        ListIter {
            list: self,
            cursor: self.head,
            remaining: self.length,
            reverse: false,
        }
    }

    /// Iterate over episodes in reverse order from `tail` to `head`.
    pub fn reversed_iter(&self) -> impl ExactSizeIterator<Item = &EpisodeNode> {
        ListIter {
            list: self,
            cursor: self.tail,
            remaining: self.length,
            reverse: true,
        }
    }

    /// Iterate over episodes in forward order alongside their `prev_id` and `next_id` links
    /// read directly from arena slots without hash lookups.
    pub(crate) fn iter_with_links(
        &self,
    ) -> impl Iterator<Item = (&EpisodeNode, Option<&str>, Option<&str>)> {
        LinkedIter {
            list: self,
            cursor: self.head,
            remaining: self.length,
        }
    }

    /// Clone all episodes into a `Vec` in forward order.
    pub fn to_vec(&self) -> Vec<EpisodeNode> {
        self.iter().cloned().collect()
    }

    /// Convert a single node in the list to [`EpisodeJson`], populated with its neighbor IDs.
    pub fn node_to_json(&self, episode_id: &str, index: Option<usize>) -> Option<EpisodeJson> {
        let idx = *self.index.get(episode_id)?;
        let slot = self.slot(idx)?;
        Some(self.slot_to_json(slot, index))
    }

    /// Serialize the full linked list and its ordered episodes to [`LinkedListJson`].
    pub fn to_json(&self) -> LinkedListJson {
        let mut episodes = Vec::with_capacity(self.length);
        let mut cursor = self.head;
        let mut idx = 0;

        while let Some(slot_idx) = cursor {
            if idx >= self.length {
                break;
            }
            let Some(slot) = self.slot(slot_idx) else {
                break;
            };
            episodes.push(self.slot_to_json(slot, Some(idx)));
            cursor = slot.next;
            idx += 1;
        }

        LinkedListJson {
            head_id: self.head_id().map(str::to_string),
            tail_id: self.tail_id().map(str::to_string),
            current_id: self.current_id().map(str::to_string),
            length: self.length,
            episodes,
        }
    }
}

struct ListIter<'a> {
    list: &'a EpisodeLinkedList,
    cursor: Option<usize>,
    remaining: usize,
    reverse: bool,
}

impl<'a> Iterator for ListIter<'a> {
    type Item = &'a EpisodeNode;

    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining == 0 {
            return None;
        }
        let idx = self.cursor?;
        let slot = self.list.slot(idx)?;
        self.cursor = if self.reverse { slot.prev } else { slot.next };
        self.remaining -= 1;
        Some(&slot.node)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl ExactSizeIterator for ListIter<'_> {}

struct LinkedIter<'a> {
    list: &'a EpisodeLinkedList,
    cursor: Option<usize>,
    remaining: usize,
}

impl<'a> Iterator for LinkedIter<'a> {
    type Item = (&'a EpisodeNode, Option<&'a str>, Option<&'a str>);

    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining == 0 {
            return None;
        }
        let idx = self.cursor?;
        let slot = self.list.slot(idx)?;
        self.cursor = slot.next;
        self.remaining -= 1;
        Some((
            &slot.node,
            self.list.slot_id(slot.prev),
            self.list.slot_id(slot.next),
        ))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl ExactSizeIterator for LinkedIter<'_> {}
