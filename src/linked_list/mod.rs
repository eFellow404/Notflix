//! Doubly linked list data structure for ordered TV show episodes.

mod iter;
mod node;

#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};

use crate::error::{NotflixError, Result};

pub use node::{EpisodeJson, EpisodeNode, LinkedListJson};

#[derive(Debug, Clone)]
struct NodeSlot {
    node: EpisodeNode,
    prev: Option<usize>,
    next: Option<usize>,
}

/// Arena-indexed doubly linked list storing a show's ordered episodes and active pointer.
///
/// Traversal to next/previous episodes is O(1) via arena indices.
/// Freed arena slots are recycled in O(1) via an internal free list.
/// An internal ID index enables O(1) jumping when selecting any episode by ID.
#[derive(Debug, Clone, Default)]
pub struct EpisodeLinkedList {
    slots: Vec<Option<NodeSlot>>,
    free_list: Vec<usize>,
    head: Option<usize>,
    tail: Option<usize>,
    current: Option<usize>,
    index: HashMap<String, usize>,
    length: usize,
}

impl EpisodeLinkedList {
    /// Create a new empty episode linked list.
    pub fn new() -> Self {
        Self::default()
    }

    /// Return the number of episodes in the list.
    pub fn len(&self) -> usize {
        self.length
    }

    /// Return `true` if the list contains no episodes.
    pub fn is_empty(&self) -> bool {
        self.length == 0
    }

    fn slot(&self, idx: usize) -> Option<&NodeSlot> {
        self.slots.get(idx).and_then(Option::as_ref)
    }

    fn slot_mut(&mut self, idx: usize) -> Option<&mut NodeSlot> {
        self.slots.get_mut(idx).and_then(Option::as_mut)
    }

    fn slot_id(&self, idx: Option<usize>) -> Option<&str> {
        self.slot(idx?).map(|s| s.node.id.as_str())
    }

    fn slot_to_json(&self, slot: &NodeSlot, index: Option<usize>) -> EpisodeJson {
        let prev_id = self.slot_id(slot.prev).map(str::to_string);
        let next_id = self.slot_id(slot.next).map(str::to_string);
        slot.node.to_json(prev_id, next_id, index)
    }

    /// Link an unlinked slot at `idx` between `prev` and `next`, updating `head` and `tail`.
    fn insert_slot_between(&mut self, idx: usize, prev: Option<usize>, next: Option<usize>) {
        if let Some(slot) = self.slot_mut(idx) {
            slot.prev = prev;
            slot.next = next;
        }
        if let Some(prev_idx) = prev {
            if let Some(prev_slot) = self.slot_mut(prev_idx) {
                prev_slot.next = Some(idx);
            }
        } else {
            self.head = Some(idx);
        }
        if let Some(next_idx) = next {
            if let Some(next_slot) = self.slot_mut(next_idx) {
                next_slot.prev = Some(idx);
            }
        } else {
            self.tail = Some(idx);
        }
    }

    /// Return a reference to the head episode node, if any.
    pub fn head(&self) -> Option<&EpisodeNode> {
        self.head.and_then(|i| self.slot(i)).map(|s| &s.node)
    }

    /// Return a reference to the tail episode node, if any.
    pub fn tail(&self) -> Option<&EpisodeNode> {
        self.tail.and_then(|i| self.slot(i)).map(|s| &s.node)
    }

    /// Return a reference to the current active episode node, if any.
    pub fn current(&self) -> Option<&EpisodeNode> {
        self.current.and_then(|i| self.slot(i)).map(|s| &s.node)
    }

    /// Return the ID of the head episode, if any.
    pub fn head_id(&self) -> Option<&str> {
        self.slot_id(self.head)
    }

    /// Return the ID of the tail episode, if any.
    pub fn tail_id(&self) -> Option<&str> {
        self.slot_id(self.tail)
    }

    /// Return the ID of the current active episode, if any.
    pub fn current_id(&self) -> Option<&str> {
        self.slot_id(self.current)
    }

    /// Return the ID of the episode immediately preceding `episode_id`, if any.
    pub fn prev_id_of(&self, episode_id: &str) -> Option<&str> {
        let idx = *self.index.get(episode_id)?;
        self.slot_id(self.slot(idx)?.prev)
    }

    /// Return the ID of the episode immediately following `episode_id`, if any.
    pub fn next_id_of(&self, episode_id: &str) -> Option<&str> {
        let idx = *self.index.get(episode_id)?;
        self.slot_id(self.slot(idx)?.next)
    }

    /// Append an [`EpisodeNode`] to the tail of the doubly linked list.
    ///
    /// Reuses a previously freed arena slot in O(1) when available.
    /// Returns [`NotflixError::Conflict`] if an episode with the same ID already exists.
    pub fn append(&mut self, node: EpisodeNode) -> Result<&EpisodeNode> {
        if self.index.contains_key(&node.id) {
            return Err(NotflixError::Conflict(format!(
                "Episode node {:?} already exists in linked list",
                node.id
            )));
        }

        let id = node.id.clone();
        let new_slot = NodeSlot {
            node,
            prev: None,
            next: None,
        };
        let slot_idx = if let Some(reused_idx) = self.free_list.pop() {
            self.slots[reused_idx] = Some(new_slot);
            reused_idx
        } else {
            let idx = self.slots.len();
            self.slots.push(Some(new_slot));
            idx
        };

        let prev = self.tail;
        self.insert_slot_between(slot_idx, prev, None);
        self.index.insert(id, slot_idx);
        self.length += 1;

        if self.current.is_none() {
            self.current = self.head;
        }

        Ok(&self
            .slot(slot_idx)
            .expect("newly inserted slot must exist")
            .node)
    }

    /// Look up an episode node by ID in O(1).
    pub fn get(&self, episode_id: &str) -> Option<&EpisodeNode> {
        let idx = *self.index.get(episode_id)?;
        self.slot(idx).map(|s| &s.node)
    }

    /// Return the zero-based position of `episode_id` in the list, or `None` if absent.
    pub fn index_of(&self, episode_id: &str) -> Option<usize> {
        let target_idx = *self.index.get(episode_id)?;
        let mut cursor = self.head;
        let mut pos = 0;
        while let Some(slot_idx) = cursor {
            if pos >= self.length {
                break;
            }
            if slot_idx == target_idx {
                return Some(pos);
            }
            cursor = self.slot(slot_idx)?.next;
            pos += 1;
        }
        None
    }

    /// Set the active episode pointer to `episode_id` in O(1).
    pub fn set_current(&mut self, episode_id: &str) -> Option<&EpisodeNode> {
        let idx = *self.index.get(episode_id)?;
        self.current = Some(idx);
        self.slot(idx).map(|s| &s.node)
    }

    /// Peek at the next episode after the active pointer without moving it.
    pub fn peek_next(&self) -> Option<&EpisodeNode> {
        match self.current {
            None => self.head(),
            Some(cur_idx) => {
                let next_idx = self.slot(cur_idx)?.next?;
                self.slot(next_idx).map(|s| &s.node)
            }
        }
    }

    /// Peek at the previous episode before the active pointer without moving it.
    pub fn peek_prev(&self) -> Option<&EpisodeNode> {
        let cur_idx = self.current?;
        let prev_idx = self.slot(cur_idx)?.prev?;
        self.slot(prev_idx).map(|s| &s.node)
    }

    /// Move the active pointer forward by one node (O(1) pointer step).
    pub fn advance_next(&mut self) -> Option<&EpisodeNode> {
        if self.current.is_none() {
            self.current = self.head;
            return self.current();
        }
        let cur_idx = self.current?;
        let next_idx = self.slot(cur_idx)?.next?;
        self.current = Some(next_idx);
        self.current()
    }

    /// Move the active pointer backward by one node (O(1) pointer step).
    pub fn step_prev(&mut self) -> Option<&EpisodeNode> {
        let cur_idx = self.current?;
        let prev_idx = self.slot(cur_idx)?.prev?;
        self.current = Some(prev_idx);
        self.current()
    }

    /// Detach the slot at `idx` from its neighbors and clear its `prev`/`next` links.
    fn unlink(&mut self, idx: usize) {
        let Some((prev, next)) = self.slot(idx).map(|s| (s.prev, s.next)) else {
            return;
        };

        if let Some(prev_idx) = prev {
            if let Some(prev_slot) = self.slot_mut(prev_idx) {
                prev_slot.next = next;
            }
        } else {
            self.head = next;
        }

        if let Some(next_idx) = next {
            if let Some(next_slot) = self.slot_mut(next_idx) {
                next_slot.prev = prev;
            }
        } else {
            self.tail = prev;
        }

        if let Some(slot) = self.slot_mut(idx) {
            slot.prev = None;
            slot.next = None;
        }
    }

    /// Unlink and remove a node by ID while keeping `head`, `tail`, and `current` valid.
    pub fn remove(&mut self, episode_id: &str) -> Option<EpisodeNode> {
        let idx = self.index.remove(episode_id)?;
        let (prev, next) = self.slot(idx).map(|s| (s.prev, s.next))?;

        if self.current == Some(idx) {
            self.current = next.or(prev);
        }

        self.unlink(idx);
        self.length -= 1;
        let removed = self.slots[idx].take()?.node;
        self.free_list.push(idx);
        Some(removed)
    }

    /// Relocate an existing node to `target_index` (clamped to valid bounds) by re-linking pointers.
    pub fn move_node(&mut self, episode_id: &str, target_index: isize) -> bool {
        let Some(&slot_idx) = self.index.get(episode_id) else {
            return false;
        };
        if self.length <= 1 {
            return false;
        }

        let max_idx = self.length - 1;
        let clamped = if target_index <= 0 {
            0
        } else {
            (target_index as usize).min(max_idx)
        };

        if self.index_of(episode_id) == Some(clamped) {
            return true;
        }

        self.unlink(slot_idx);

        let (prev, next) = if clamped == 0 {
            (None, self.head)
        } else if clamped >= max_idx {
            (self.tail, None)
        } else {
            let mut cursor = self.head;
            for _ in 0..clamped {
                cursor = cursor.and_then(|c| self.slot(c)?.next);
            }
            match cursor {
                Some(c) => (self.slot(c).and_then(|s| s.prev), Some(c)),
                None => (self.tail, None),
            }
        };

        self.insert_slot_between(slot_idx, prev, next);
        true
    }

    /// Verify structural integrity of the doubly linked list and arena free list.
    pub fn validate_invariants(&self) -> bool {
        let mut free_seen = HashSet::with_capacity(self.free_list.len());
        for &free_idx in &self.free_list {
            if free_idx >= self.slots.len()
                || self.slots[free_idx].is_some()
                || !free_seen.insert(free_idx)
            {
                return false;
            }
        }
        if self.length + self.free_list.len() != self.slots.len() {
            return false;
        }

        if self.length == 0 {
            return self.head.is_none()
                && self.tail.is_none()
                && self.current.is_none()
                && self.index.is_empty();
        }

        let (Some(head_idx), Some(tail_idx)) = (self.head, self.tail) else {
            return false;
        };
        let (Some(head_slot), Some(tail_slot)) = (self.slot(head_idx), self.slot(tail_idx)) else {
            return false;
        };
        if head_slot.prev.is_some() || tail_slot.next.is_some() {
            return false;
        }

        let mut seen = HashSet::with_capacity(self.length);
        let mut cursor = Some(head_idx);
        let mut prev_idx: Option<usize> = None;

        while let Some(cur_idx) = cursor {
            let Some(slot) = self.slot(cur_idx) else {
                return false;
            };
            if slot.prev != prev_idx {
                return false;
            }
            if self.index.get(&slot.node.id).copied() != Some(cur_idx) {
                return false;
            }
            if !seen.insert(slot.node.id.as_str()) {
                return false;
            }
            prev_idx = Some(cur_idx);
            cursor = slot.next;
        }

        if prev_idx != Some(tail_idx) {
            return false;
        }
        if seen.len() != self.length || self.index.len() != self.length {
            return false;
        }
        if let Some(cur_idx) = self.current {
            let Some(cur_slot) = self.slot(cur_idx) else {
                return false;
            };
            if !seen.contains(cur_slot.node.id.as_str()) {
                return false;
            }
        }
        true
    }

    /// Construct a linked list from an already-ordered sequence of nodes.
    pub fn from_ordered_nodes(nodes: Vec<EpisodeNode>, current_id: Option<&str>) -> Self {
        let mut list = Self {
            slots: Vec::with_capacity(nodes.len()),
            index: HashMap::with_capacity(nodes.len()),
            ..Self::default()
        };
        for node in nodes {
            let _ = list.append(node);
        }
        if let Some(cid) = current_id {
            list.set_current(cid);
        }
        list
    }

    /// Rehydrate the doubly linked list by walking persisted `head -> next` pointers.
    ///
    /// Any orphaned nodes not reachable from `head_id` are appended deterministically
    /// in their original input order.
    pub fn from_persisted(
        nodes: Vec<EpisodeNode>,
        next_map: &HashMap<String, Option<String>>,
        head_id: Option<&str>,
        current_id: Option<&str>,
    ) -> Self {
        let mut original_order = Vec::with_capacity(nodes.len());
        let mut by_id = HashMap::with_capacity(nodes.len());
        for node in nodes {
            original_order.push(node.id.clone());
            by_id.insert(node.id.clone(), node);
        }

        let mut ordered = Vec::with_capacity(by_id.len());
        let mut cursor_id: Option<&str> = head_id;

        while let Some(cid) = cursor_id {
            let Some(node) = by_id.remove(cid) else {
                break;
            };
            ordered.push(node);
            cursor_id = next_map.get(cid).and_then(Option::as_deref);
        }

        // Recover any orphaned nodes deterministically
        if !by_id.is_empty() {
            for id in original_order {
                if let Some(node) = by_id.remove(&id) {
                    ordered.push(node);
                }
            }
        }

        Self::from_ordered_nodes(ordered, current_id)
    }
}
