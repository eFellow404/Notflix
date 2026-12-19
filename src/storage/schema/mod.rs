//! SQLite schema definitions, migrations, row mappers, and shared low-level DB helpers.

mod ddl;
mod linked_list_io;
mod mappers;

pub use ddl::{default_db_path, default_server_db_path, WATCHED_THRESHOLD};
pub(in crate::storage) use ddl::{
    migrate_schema, MIN_INTRO_DURATION_SEC, SCHEMA_SQL, WATCH_HISTORY_EXPORT_VERSION,
};
pub(in crate::storage) use linked_list_io::{
    build_node, load_all_episodes_by_show_for, load_linked_list, load_linked_list_for,
    overlay_episode_for_scope, overlay_show_for_scope, overlay_show_user_state,
    persist_linked_list, reload_overlaid_list_for, set_current_episode_pointer_for,
    upsert_user_episode_state, ShowEpisodeRows,
};
pub(in crate::storage) use mappers::{
    delete_stale_timestamped_rows, fetch_episode, fetch_show, fetch_shows_for, is_rfc3339_expired,
    map_constraint_err, resolve_scoped_duration, row_to_node,
};
