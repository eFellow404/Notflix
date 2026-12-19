//! Unit tests for [`super::EpisodeLinkedList`].

use super::*;

fn make_node(id: &str) -> EpisodeNode {
    EpisodeNode {
        id: id.to_string(),
        show_id: "show-1".to_string(),
        file_path: format!("/videos/{id}.mp4"),
        relative_path: format!("{id}.mp4"),
        filename: format!("{id}.mp4"),
        title: id.to_string(),
        season: Some(1),
        episode_number: None,
        disc: None,
        is_extra: false,
        confidence: 0.95,
        sort_reason: "test".to_string(),
        position_sec: 0.0,
        duration_sec: 1200.0,
        watched: false,
        file_size: 1024,
        intro_start_sec: None,
        intro_end_sec: None,
        intro_confidence: 0.0,
        intro_source: String::new(),
        outro_start_sec: None,
        outro_source: String::new(),
    }
}

#[test]
fn free_list_reuses_slots_and_preserves_invariants() {
    let mut list = EpisodeLinkedList::new();
    for i in 1..=5 {
        list.append(make_node(&format!("ep{i}"))).unwrap();
    }
    assert_eq!(list.slots.len(), 5);
    assert!(list.free_list.is_empty());
    assert!(list.validate_invariants());

    // Remove head, middle, and tail
    assert!(list.remove("ep1").is_some());
    assert!(list.remove("ep3").is_some());
    assert!(list.remove("ep5").is_some());
    assert_eq!(list.len(), 2);
    assert_eq!(list.slots.len(), 5);
    assert_eq!(list.free_list.len(), 3);
    assert!(list.validate_invariants());

    // Appending 3 nodes must reuse the 3 freed slots without growing the arena
    for i in 6..=8 {
        list.append(make_node(&format!("ep{i}"))).unwrap();
    }
    assert_eq!(list.len(), 5);
    assert_eq!(list.slots.len(), 5);
    assert!(list.free_list.is_empty());
    assert!(list.validate_invariants());

    let forward: Vec<&str> = list.iter().map(|n| n.id.as_str()).collect();
    let reverse: Vec<&str> = list.reversed_iter().map(|n| n.id.as_str()).collect();
    assert_eq!(forward, vec!["ep2", "ep4", "ep6", "ep7", "ep8"]);
    assert_eq!(reverse, vec!["ep8", "ep7", "ep6", "ep4", "ep2"]);
    assert_eq!(list.iter().len(), 5);
    assert_eq!(list.reversed_iter().len(), 5);
    assert_eq!(list.iter().size_hint(), (5, Some(5)));

    // Repeated remove/append cycles keep arena size strictly bounded
    for cycle in 0..50 {
        let remove_id = list.head_id().unwrap().to_string();
        assert!(list.remove(&remove_id).is_some());
        list.append(make_node(&format!("cyc-{cycle}"))).unwrap();
        assert_eq!(list.len(), 5);
        assert_eq!(list.slots.len(), 5);
        assert!(list.free_list.is_empty());
        assert!(list.validate_invariants());
    }

    // Drain completely and repopulate from the free list
    let all_ids: Vec<String> = list.iter().map(|n| n.id.clone()).collect();
    for id in all_ids {
        assert!(list.remove(&id).is_some());
        assert!(list.validate_invariants());
    }
    assert!(list.is_empty());
    assert_eq!(list.slots.len(), 5);
    assert_eq!(list.free_list.len(), 5);

    list.append(make_node("fresh-1")).unwrap();
    list.append(make_node("fresh-2")).unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list.slots.len(), 5);
    assert_eq!(list.free_list.len(), 3);
    assert_eq!(list.current_id(), Some("fresh-1"));
    assert!(list.validate_invariants());
}

#[test]
fn iter_with_links_index_of_and_from_persisted_match_structure() {
    let mut next_map = HashMap::new();
    next_map.insert("ep2".to_string(), Some("ep1".to_string()));
    next_map.insert("ep1".to_string(), None);

    let list = EpisodeLinkedList::from_persisted(
        vec![make_node("ep1"), make_node("ep2"), make_node("orphan")],
        &next_map,
        Some("ep2"),
        Some("ep1"),
    );

    let links: Vec<(&str, Option<&str>, Option<&str>)> = list
        .iter_with_links()
        .map(|(n, prev, next)| (n.id.as_str(), prev, next))
        .collect();
    assert_eq!(
        links,
        vec![
            ("ep2", None, Some("ep1")),
            ("ep1", Some("ep2"), Some("orphan")),
            ("orphan", Some("ep1"), None),
        ]
    );
    assert_eq!(list.index_of("ep2"), Some(0));
    assert_eq!(list.index_of("ep1"), Some(1));
    assert_eq!(list.index_of("orphan"), Some(2));
    assert_eq!(list.index_of("missing"), None);
}
