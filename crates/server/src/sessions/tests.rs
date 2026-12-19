use super::jobs::{unresolved_jobs, SHELL_TOOL};
use super::lifecycle::SESSIONS_DIR;
use super::workspace::WORKSPACES_DIR;
use srud_core::session_event::SessionEvent;

use std::env;

use crate::config::HOME_VAR;
use crate::test_env::{self, Guard};

use super::*;
use srud_core::tools::ToolPolicy;
use srud_core::types::ResponseItem;

/// A manager whose default workspaces land under a configuration directory
/// of its own, so a test never writes into the developer's home.
fn manager() -> (SessionManager, Guard) {
    let guard = Guard::take(&[HOME_VAR]);
    env::set_var(HOME_VAR, test_env::unique_dir("srud-sessions"));
    (SessionManager::new(), guard)
}

/// Creates a session with no directory of its own asked for, failing the
/// test rather than the caller when the workspace cannot be made.
async fn create(manager: &SessionManager) -> SessionId {
    manager
        .create(None, None)
        .await
        .expect("the workspace is creatable")
}

#[tokio::test]
async fn cancelling_jobs_signals_every_live_session() {
    let (manager, _guard) = manager();
    let id = create(&manager).await;
    let session = manager.get(&id).expect("the session");
    let job = session
        .jobs()
        .start(srud_core::jobs::JobKind::Shell, "sleep 60");

    assert_eq!(manager.running_jobs(), 1);
    assert_eq!(manager.cancel_jobs(), 1);
    assert!(job.cancel.is_cancelled());

    session
        .jobs()
        .finish(job.id, srud_core::jobs::JobEnd::killed("test"));
    assert_eq!(manager.running_jobs(), 0);
}

/// Waits for the workspace removal `remove` fires in the background.
///
/// The reply stops short of the directory on purpose — holding it open for
/// thousands of files would hold the delete open with it — so a test that
/// read the directory the instant the reply landed would race a removal it
/// cannot see.
async fn wait_until_gone(path: &Path) -> bool {
    for _ in 0..200 {
        if !path.exists() {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    false
}

/// The path of a session's log, found by the id in its filename.
///
/// Searched rather than recomputed: the name carries the moment the session
/// was created, which only the write path knows.
fn session_log_path(id: &SessionId) -> PathBuf {
    let home = env::var(HOME_VAR).expect("the test home");
    let mut dirs = vec![PathBuf::from(home).join(SESSIONS_DIR)];
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                dirs.push(path);
            } else if path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .ends_with(&format!("-{id}.jsonl"))
            {
                return path;
            }
        }
    }
    panic!("no log for session {id}");
}

/// The title records a session's log holds, oldest first.
async fn recorded_titles(id: &SessionId) -> Vec<Option<String>> {
    let path = session_log_path(id);
    srud_core::session_store::read(&path)
        .await
        .expect("a log to read")
        .entries
        .into_iter()
        .filter_map(|entry| match entry.event {
            SessionEvent::Title { title } => Some(title),
            _ => None,
        })
        .collect()
}

/// The model records a session's log holds, oldest first.
async fn recorded_models(id: &SessionId) -> Vec<Option<String>> {
    let path = session_log_path(id);
    srud_core::session_store::read(&path)
        .await
        .expect("a log to read")
        .entries
        .into_iter()
        .filter_map(|entry| match entry.event {
            SessionEvent::Model { model } => Some(model),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn every_title_change_reaches_the_log() {
    // The title is not derivable — a model wrote it, or a client chose it — so
    // a session that cannot find it in its log comes back unnamed. Clearing
    // has to be recorded too, or the cleared name comes back.
    let (manager, _env) = manager();
    let id = create(&manager).await;

    manager.name_if_unnamed(&id, "derived").await.unwrap();
    manager.set_title(&id, "chosen by the user").await.unwrap();
    manager.set_title(&id, "   ").await.unwrap();

    assert_eq!(
        recorded_titles(&id).await,
        vec![
            Some("derived".to_string()),
            Some("chosen by the user".to_string()),
            // `None` is a cleared title, written rather than omitted.
            None,
        ]
    );
}

#[tokio::test]
async fn a_second_prompt_does_not_record_the_name_it_lost() {
    // Latest-wins, so an extra record would be the title a reader took even
    // though the session never adopted it.
    let (manager, _env) = manager();
    let id = create(&manager).await;

    manager.name_if_unnamed(&id, "first").await.unwrap();
    assert!(!manager.name_if_unnamed(&id, "second").await.unwrap());

    assert_eq!(recorded_titles(&id).await, vec![Some("first".to_string())]);
}

#[test]
fn a_directory_named_another_way_is_the_same_directory() {
    // ACP has the client name the session's cwd again on load, and a trailing
    // separator is not a different directory.
    let dir = std::env::temp_dir();
    let with_slash = dir.join("");

    assert!(same_directory(&dir, &with_slash));
    assert!(!same_directory(&dir, Path::new("/definitely/not/this")));
}

#[tokio::test]
async fn create_then_get_round_trips_the_id() {
    let (manager, _env) = manager();
    let id = create(&manager).await;
    let session = manager.get(&id).expect("the session is registered");
    assert_eq!(session.id().to_string(), id.0.as_ref());
}

#[tokio::test]
async fn create_makes_a_working_directory_for_the_session() {
    let (manager, _env) = manager();
    let id = create(&manager).await;
    let session = manager.get(&id).expect("the session is registered");
    let cwd = session.cwd();
    assert!(cwd.is_dir(), "the working directory exists: {cwd:?}");

    let root = config::home()
        .expect("a configuration directory")
        .join(WORKSPACES_DIR);
    assert!(cwd.starts_with(&root), "{cwd:?} lives under {root:?}");
    assert_eq!(
        cwd.file_name().map(|name| name.to_string_lossy()),
        Some(id.0.as_ref().into()),
        "the directory is named by the session id"
    );
}

#[tokio::test]
async fn sessions_get_their_own_working_directory() {
    let (manager, _env) = manager();
    let a = manager.get(&create(&manager).await).expect("registered");
    let b = manager.get(&create(&manager).await).expect("registered");
    assert_ne!(a.cwd(), b.cwd());
}

#[tokio::test]
async fn a_directory_the_client_named_is_used_as_it_stands() {
    let (manager, _env) = manager();
    let chosen = test_env::unique_dir("srud-chosen");

    let id = manager
        .create(Some(chosen.clone()), None)
        .await
        .expect("no workspace is needed");

    assert_eq!(manager.get(&id).expect("registered").cwd(), chosen);
    let workspaces = config::home()
        .expect("a configuration directory")
        .join(WORKSPACES_DIR);
    assert!(
        !workspaces.exists(),
        "a named directory is used, not one made for the session: {}",
        workspaces.display()
    );
}

/// The workspace the session would have been given, whether or not it has
/// been created yet.
fn workspaces_root() -> PathBuf {
    config::home()
        .expect("a configuration directory")
        .join(WORKSPACES_DIR)
}

/// Asserts a session was given a workspace of its own rather than working
/// where it was pointed.
fn assert_given_a_workspace(manager: &SessionManager, id: &SessionId, why: &str) {
    let cwd = manager.get(id).expect("registered").cwd().to_path_buf();
    assert!(cwd.is_dir(), "{why}, and it exists: {cwd:?}");
    assert!(
        cwd.starts_with(workspaces_root()),
        "{why}: {cwd:?} is not under {}",
        workspaces_root().display()
    );
}

#[tokio::test]
async fn nothing_named_for_the_client_means_a_workspace() {
    let (manager, _env) = manager();
    let id = manager
        .create(Some(PathBuf::new()), None)
        .await
        .expect("created");

    assert_given_a_workspace(&manager, &id, "an empty path names no directory");
}

#[tokio::test]
async fn a_path_that_does_not_exist_means_a_workspace() {
    let (manager, _env) = manager();
    let gone = test_env::unique_dir("srud-gone").join("never-created");

    let id = manager.create(Some(gone), None).await.expect("created");

    assert_given_a_workspace(&manager, &id, "a directory that is not there");
}

#[tokio::test]
async fn a_file_where_a_directory_belongs_means_a_workspace() {
    let (manager, _env) = manager();
    let file = test_env::unique_dir("srud-file").join("a-file");
    std::fs::write(&file, "not a directory").expect("a file");

    let id = manager.create(Some(file), None).await.expect("created");

    assert_given_a_workspace(&manager, &id, "a file is not a working directory");
}

#[tokio::test]
async fn a_relative_path_means_a_workspace() {
    let (manager, _env) = manager();

    let id = manager
        .create(Some(PathBuf::from("relative/path")), None)
        .await
        .expect("created");

    assert_given_a_workspace(
        &manager,
        &id,
        "a relative path would resolve against the agent's own directory",
    );
}

#[tokio::test]
async fn removing_a_session_removes_the_workspace_it_created() {
    let (manager, _env) = manager();
    let id = create(&manager).await;
    let cwd = manager.get(&id).expect("registered").cwd().to_path_buf();

    assert!(manager.remove(&id).await);

    assert!(wait_until_gone(&cwd).await, "{cwd:?} went with the session");
}

#[tokio::test]
async fn removing_a_session_leaves_a_directory_the_client_named() {
    let (manager, _env) = manager();
    let chosen = test_env::unique_dir("srud-chosen");
    let id = manager
        .create(Some(chosen.clone()), None)
        .await
        .expect("created");

    assert!(manager.remove(&id).await);

    assert!(
        chosen.exists(),
        "the user's files are not the agent's to delete"
    );
}

#[tokio::test]
async fn removing_a_fork_first_leaves_the_source_its_workspace() {
    // A fork stands in its source's directory, so the directory is not the
    // fork's to take with it.
    let (manager, _env) = manager();
    let source = create(&manager).await;
    let cwd = manager
        .get(&source)
        .expect("registered")
        .cwd()
        .to_path_buf();
    let fork = manager.fork(&source, None).await.expect("forked");

    assert!(manager.remove(&fork).await);

    assert!(cwd.exists(), "the source still works in {cwd:?}");
    assert!(manager.remove(&source).await);
    assert!(wait_until_gone(&cwd).await, "{cwd:?} went with the source");
}

#[tokio::test]
async fn a_shared_workspace_goes_with_its_last_session() {
    // Deleted in any order: the directory survives until the last session
    // standing in it goes, whoever that is — here a fork of a fork outlives
    // its source.
    let (manager, _env) = manager();
    let source = create(&manager).await;
    let cwd = manager
        .get(&source)
        .expect("registered")
        .cwd()
        .to_path_buf();
    let fork = manager.fork(&source, None).await.expect("forked");
    let fork_of_fork = manager.fork(&fork, None).await.expect("forked again");

    assert!(manager.remove(&source).await);
    assert!(cwd.exists(), "two forks still work in {cwd:?}");

    assert!(manager.remove(&fork).await);
    assert!(cwd.exists(), "one fork still works in {cwd:?}");

    assert!(manager.remove(&fork_of_fork).await);
    assert!(
        wait_until_gone(&cwd).await,
        "{cwd:?} went with its last session"
    );
}

#[test]
fn unknown_id_resolves_to_none() {
    let (manager, _env) = manager();
    assert!(manager.get(&SessionId::new("nope")).is_none());
}

#[tokio::test]
async fn remove_drops_the_session() {
    let (manager, _env) = manager();
    let id = create(&manager).await;
    assert!(manager.remove(&id).await);
    assert!(!manager.remove(&id).await, "a second removal finds nothing");
    assert!(manager.is_empty());
}

#[tokio::test]
async fn a_new_session_has_no_title() {
    let (manager, _env) = manager();
    let id = create(&manager).await;
    assert_eq!(manager.title(&id), None);
    assert!(manager.list(None).await[0].title.is_none());
}

#[tokio::test]
async fn name_if_unnamed_only_the_first_caller_wins() {
    let (manager, _env) = manager();
    let id = create(&manager).await;
    assert!(manager.name_if_unnamed(&id, "first message").await.unwrap());
    // A later prompt must not clobber the name the session already has.
    assert!(!manager
        .name_if_unnamed(&id, "second message")
        .await
        .unwrap());
    assert_eq!(manager.title(&id).as_deref(), Some("first message"));
}

#[tokio::test]
async fn set_title_overwrites_and_reports_unknown_ids() {
    let (manager, _env) = manager();
    let id = create(&manager).await;
    assert!(manager.name_if_unnamed(&id, "derived").await.unwrap());
    assert!(manager.set_title(&id, "chosen by the user").await.unwrap());
    assert_eq!(manager.title(&id).as_deref(), Some("chosen by the user"));
    assert!(!manager
        .set_title(&SessionId::new("nope"), "x")
        .await
        .unwrap());
}

#[tokio::test]
async fn a_blank_title_clears_the_name() {
    let (manager, _env) = manager();
    let id = create(&manager).await;
    manager.name_if_unnamed(&id, "named").await.unwrap();
    assert!(manager.set_title(&id, "   \n  ").await.unwrap());
    assert_eq!(manager.title(&id), None);
    // Cleared means unnamed, so the next prompt may name it again.
    assert!(manager.name_if_unnamed(&id, "named again").await.unwrap());
}

#[tokio::test]
async fn a_session_records_the_model_it_starts_on() {
    // Written at creation rather than set afterwards, so a session is never
    // announced with no model recorded.
    let (manager, _env) = manager();
    let id = manager
        .create(None, Some("openai/gpt-4o".to_string()))
        .await
        .expect("created");

    assert_eq!(manager.model(&id).as_deref(), Some("openai/gpt-4o"));
    assert_eq!(
        recorded_models(&id).await,
        vec![Some("openai/gpt-4o".to_string())]
    );
}

#[tokio::test]
async fn a_session_profile_carries_its_model_and_agent_policy() {
    use srud_core::tools::{ToolId, ToolSource};

    let (manager, _env) = manager();
    let id = manager
        .create(None, Some("openai/gpt-4o".to_string()))
        .await
        .expect("created");
    let policy = ToolPolicy {
        deny: vec![ToolId {
            source: ToolSource::Builtin,
            local: "shell".into(),
        }],
        ..ToolPolicy::default()
    };

    let profile = manager.profile(&id, &policy).expect("a live session");

    assert_eq!(profile.model.as_deref(), Some("openai/gpt-4o"));
    assert_eq!(
        profile.tools.deny.len(),
        1,
        "an unprepared session falls back to the agent's policy"
    );
    assert!(profile.instructions.is_empty());
}

#[tokio::test]
async fn a_session_created_with_no_model_records_none() {
    // No record at all, rather than a `null` a reader would have to tell
    // apart from a cleared selection.
    let (manager, _env) = manager();
    let id = create(&manager).await;

    assert_eq!(manager.model(&id), None);
    assert!(recorded_models(&id).await.is_empty());
}

#[tokio::test]
async fn every_model_change_reaches_the_log() {
    // The model is not derivable and not constant: a session resumed without
    // this would run on whatever the default is that day, over a conversation
    // another model wrote.
    let (manager, _env) = manager();
    let id = manager
        .create(None, Some("openai/gpt-4o".to_string()))
        .await
        .expect("created");

    manager
        .set_model(&id, Some("deepseek/deepseek-chat".to_string()))
        .await
        .unwrap();

    assert_eq!(
        recorded_models(&id).await,
        vec![
            Some("openai/gpt-4o".to_string()),
            Some("deepseek/deepseek-chat".to_string()),
        ]
    );
}

#[tokio::test]
async fn setting_a_model_on_an_unknown_session_reports_it() {
    let (manager, _env) = manager();

    assert!(!manager
        .set_model(&SessionId::new("nope"), Some("openai/gpt-4o".to_string()))
        .await
        .unwrap());
}

#[tokio::test]
async fn a_restored_session_remembers_the_model_it_ran_on() {
    // The point of recording it: a restart rebuilds the session, and the
    // model it was using has to come back with it.
    let (manager, _env) = manager();
    let chosen = test_env::unique_dir("srud-model-restore");
    let id = manager
        .create(Some(chosen.clone()), Some("openai/gpt-4o".to_string()))
        .await
        .expect("created");
    manager.forget(&id);

    let loaded = manager
        .restore(&id, &chosen)
        .await
        .expect("the session comes back");

    assert_eq!(loaded.model.as_deref(), Some("openai/gpt-4o"));
    assert_eq!(manager.model(&id).as_deref(), Some("openai/gpt-4o"));
}

#[tokio::test]
async fn titles_collapse_to_a_single_line() {
    let (manager, _env) = manager();
    let id = create(&manager).await;
    manager
        .set_title(&id, "  fix   the\n\n  timestamp  ")
        .await
        .unwrap();
    assert_eq!(manager.title(&id).as_deref(), Some("fix the timestamp"));
}

#[tokio::test]
async fn list_reports_the_title() {
    let (manager, _env) = manager();
    let named = create(&manager).await;
    manager.set_title(&named, "Named session").await.unwrap();
    let listed = manager.list(None).await;
    let titled = listed
        .iter()
        .find(|info| info.session_id == named)
        .expect("the named session is listed");
    assert_eq!(titled.title.as_deref(), Some("Named session"));
}

#[tokio::test]
async fn list_keeps_only_the_sessions_of_the_named_directory() {
    let (manager, _env) = manager();
    let here = test_env::unique_dir("srud-listed-here");
    let elsewhere = test_env::unique_dir("srud-listed-elsewhere");
    let kept = manager
        .create(Some(here.clone()), None)
        .await
        .expect("the directory is usable");
    let dropped = manager
        .create(Some(elsewhere), None)
        .await
        .expect("the directory is usable");

    let listed: Vec<SessionId> = manager
        .list(Some(&here))
        .await
        .into_iter()
        .map(|info| info.session_id)
        .collect();
    assert_eq!(listed, vec![kept.clone()]);

    // A session outliving this run is filtered by the directory its log
    // records, not only the ones still in memory.
    manager.forget(&kept);
    manager.forget(&dropped);
    let stored: Vec<SessionId> = manager
        .list(Some(&here))
        .await
        .into_iter()
        .map(|info| info.session_id)
        .collect();
    assert_eq!(stored, vec![kept]);
}

#[tokio::test]
async fn list_reports_a_session_that_only_exists_on_disk() {
    // The case a restart produces: nothing in memory, every session on disk.
    // A client can only be shown a session it was told about, so a session the
    // agent will not name cannot be loaded.
    let (manager, _env) = manager();
    let named = create(&manager).await;
    manager
        .set_title(&named, "From an earlier run")
        .await
        .unwrap();
    manager.remove(&named).await;

    let listed = manager.list(None).await;

    assert!(
        listed.is_empty(),
        "the log went with the session: {:?}",
        listed.iter().map(|i| i.title.clone()).collect::<Vec<_>>()
    );

    // Written the way an earlier run would have left it: a log, and no entry.
    let second = create(&manager).await;
    manager.set_title(&second, "Still there").await.unwrap();
    manager.forget(&second);
    let on_disk = manager.list(None).await;
    let found = on_disk
        .iter()
        .find(|info| info.session_id == second)
        .expect("a session only on disk is still listed");
    assert_eq!(found.title.as_deref(), Some("Still there"));
    assert!(
        found.updated_at.is_some(),
        "and it says when it was last active, or the sidebar cannot order it"
    );
}

#[tokio::test]
async fn list_skips_a_log_named_for_no_session() {
    // A log renamed or copied away still describes the session inside it, but
    // `session/load` finds a log by the id in its filename. Listing it would
    // offer a client a session it can select and never open.
    let (manager, _env) = manager();
    let id = create(&manager).await;
    manager.set_title(&id, "Renamed away").await.unwrap();
    manager.forget(&id);

    let path = session_log_path(&id);
    std::fs::rename(
        &path,
        path.with_file_name("session-20000101T000000_renamed.jsonl"),
    )
    .expect("the log can be renamed");

    assert!(
        manager.list(None).await.is_empty(),
        "a log no filename carries the id for describes no session a client could open"
    );
    assert!(
        matches!(
            manager.restore(&id, Path::new("")).await,
            Err(RestoreError::NotFound(_))
        ),
        "which is because `session/load` cannot find it either"
    );
}

#[tokio::test]
async fn list_reports_a_stored_session_newest_first() {
    // A sidebar reads as a conversation list, so the one just used is the one
    // at the top. The order comes from each log's own last line, which is the
    // only thing that says when a session was last active.
    let (manager, _env) = manager();
    let older = create(&manager).await;
    // A log records time to the millisecond, so two sessions made in the same
    // one would be in whatever order the walk found them.
    std::thread::sleep(std::time::Duration::from_millis(2));
    let newer = create(&manager).await;
    manager.forget(&older);
    manager.forget(&newer);

    let listed: Vec<String> = manager
        .list(None)
        .await
        .iter()
        .map(|info| info.session_id.to_string())
        .collect();

    assert_eq!(listed, vec![newer.0.to_string(), older.0.to_string()]);
}

#[tokio::test]
async fn a_live_session_is_listed_from_memory_not_from_its_log() {
    // Its title in memory is the one just accepted; the log only learns of it
    // when the next record is written.
    let (manager, _env) = manager();
    let id = create(&manager).await;
    manager.set_title(&id, "Accepted").await.unwrap();

    let listed = manager.list(None).await;

    assert_eq!(listed.len(), 1, "listed once, not once per source");
    assert_eq!(listed[0].title.as_deref(), Some("Accepted"));
}

#[tokio::test]
async fn closing_a_session_keeps_its_log() {
    // Closing is not deleting: the session is over, and the next listing is how
    // a client learns it can be loaded again.
    let (manager, _env) = manager();
    let id = create(&manager).await;
    manager.set_title(&id, "Finished").await.unwrap();

    assert!(manager.forget(&id));
    assert!(manager.is_empty(), "it takes no more turns");
    assert!(!manager.forget(&id), "and is not held a second time");

    let listed = manager.list(None).await;
    assert_eq!(listed.len(), 1, "but it is still there to load");
    assert_eq!(listed[0].title.as_deref(), Some("Finished"));
}

#[tokio::test]
async fn removing_a_stored_session_takes_its_workspace() {
    // Deleting from the sidebar without ever opening it: the workspace is the
    // agent's to remove, and it only knows the directory from the log.
    let (manager, _env) = manager();
    let id = create(&manager).await;
    let cwd = manager.get(&id).expect("registered").cwd().to_path_buf();
    manager.forget(&id);

    assert!(manager.remove(&id).await);

    assert!(wait_until_gone(&cwd).await, "{cwd:?} went with the session");
    assert!(manager.list(None).await.is_empty(), "and so does its log");
}

#[tokio::test]
async fn removing_a_stored_session_leaves_a_directory_the_client_named() {
    let (manager, _env) = manager();
    let chosen = test_env::unique_dir("srud-chosen-stored");
    let id = manager
        .create(Some(chosen.clone()), None)
        .await
        .expect("created");
    manager.forget(&id);

    assert!(manager.remove(&id).await);

    assert!(
        chosen.exists(),
        "the user's files are not the agent's to delete, loaded or not"
    );
}

#[tokio::test]
async fn removing_a_session_takes_its_log() {
    // Otherwise the next listing brings a deleted session back.
    let (manager, _env) = manager();
    let id = create(&manager).await;

    assert!(manager.remove(&id).await);

    assert!(manager.list(None).await.is_empty(), "the log went too");
}

#[tokio::test]
async fn removing_the_last_log_takes_its_date_directories() {
    // The log's own directory says nothing once empty. The store root stays:
    // it is where the next session's log goes.
    let (manager, _env) = manager();
    let id = create(&manager).await;
    let log = session_log_path(&id);
    let day = log.parent().expect("the day directory").to_path_buf();
    let month = day.parent().expect("the month directory").to_path_buf();
    let year = month.parent().expect("the year directory").to_path_buf();
    let root = year.parent().expect("the store root").to_path_buf();

    assert!(manager.remove(&id).await);

    assert!(!day.exists(), "{day:?} went with its last log");
    assert!(!month.exists(), "{month:?} went with its last day");
    assert!(!year.exists(), "{year:?} went with its last month");
    assert!(root.exists(), "{root:?} is the store and stays");
}

#[tokio::test]
async fn removing_one_of_two_logs_keeps_their_date_directories() {
    let (manager, _env) = manager();
    let first = create(&manager).await;
    let second = create(&manager).await;
    let first_log = session_log_path(&first);
    let day = first_log.parent().expect("the day directory").to_path_buf();
    assert_eq!(session_log_path(&second).parent(), Some(day.as_path()));

    assert!(manager.remove(&first).await);

    assert!(day.exists(), "{day:?} still holds the other log");
}

#[tokio::test]
async fn list_reports_the_working_directory_for_every_session() {
    let (manager, _env) = manager();
    let mut expected = [create(&manager).await, create(&manager).await];
    expected.sort_by_key(ToString::to_string);

    let mut listed = manager.list(None).await;
    listed.sort_by_key(|info| info.session_id.to_string());

    let ids: Vec<String> = listed
        .iter()
        .map(|info| info.session_id.to_string())
        .collect();
    assert_eq!(
        ids,
        expected.iter().map(ToString::to_string).collect::<Vec<_>>()
    );
    assert!(
        listed.iter().all(|info| info.cwd.is_dir()),
        "every listed session reports the directory it works in"
    );
}

#[test]
fn a_lost_background_job_is_reported_from_history() {
    let history = vec![
        ResponseItem::FunctionCall {
            call_id: "c1".into(),
            name: SHELL_TOOL.into(),
            arguments: r#"{"command":"npm test","run_in_background":true}"#.into(),
        },
        ResponseItem::FunctionCallOutput {
            call_id: "c1".into(),
            output: r#"{"status":"running","job_id":"job-3","output":"","lossy":false}"#.into(),
            is_error: false,
            images: Vec::new(),
        },
        ResponseItem::user("still there?"),
    ];

    assert_eq!(
        unresolved_jobs(&history),
        vec![("npm test".to_string(), "job-3".parse().expect("a job id"))]
    );
}

#[test]
fn a_job_whose_completion_was_delivered_is_not_reported_lost() {
    let history = vec![
        ResponseItem::FunctionCall {
            call_id: "c1".into(),
            name: SHELL_TOOL.into(),
            arguments: r#"{"command":"npm test","run_in_background":true}"#.into(),
        },
        ResponseItem::FunctionCallOutput {
            call_id: "c1".into(),
            output: r#"{"status":"running","job_id":"job-3","output":"","lossy":false}"#.into(),
            is_error: false,
            images: Vec::new(),
        },
        ResponseItem::user(
            "<job-result>\n  <job id=\"job-3\" kind=\"shell\" status=\"completed\">\
             npm test — exit code: 0</job>\n</job-result>",
        ),
    ];

    assert!(unresolved_jobs(&history).is_empty());
}

#[test]
fn a_job_the_model_already_handled_is_not_reported_lost() {
    let history = vec![
        ResponseItem::FunctionCall {
            call_id: "c1".into(),
            name: SHELL_TOOL.into(),
            arguments: r#"{"command":"npm test","run_in_background":true}"#.into(),
        },
        ResponseItem::FunctionCallOutput {
            call_id: "c1".into(),
            output: r#"{"status":"running","job_id":"job-3","output":"","lossy":false}"#
                .into(),
            is_error: false,
            images: Vec::new(),
        },
        // The model read job-3's terminal state through `job_output`.
        ResponseItem::FunctionCallOutput {
            call_id: "c2".into(),
            output: r#"{"job":{"id":"job-3","kind":"shell","label":"npm test","status":"completed","detail":"exit code: 0"},"output":"","truncated":false,"lossy":false}"#
                .into(),
            is_error: false,
            images: Vec::new(),
        },
        ResponseItem::FunctionCall {
            call_id: "c3".into(),
            name: SHELL_TOOL.into(),
            arguments: r#"{"command":"sleep 500","run_in_background":true}"#.into(),
        },
        ResponseItem::FunctionCallOutput {
            call_id: "c3".into(),
            output: r#"{"status":"running","job_id":"job-4","output":"","lossy":false}"#
                .into(),
            is_error: false,
            images: Vec::new(),
        },
        // The model stopped job-4 itself, so its notice was suppressed.
        ResponseItem::FunctionCallOutput {
            call_id: "c4".into(),
            output: r#"{"outcome":"cancellation-requested","job":{"id":"job-4","kind":"shell","label":"sleep 500","status":"running","detail":null}}"#
                .into(),
            is_error: false,
            images: Vec::new(),
        },
    ];

    assert!(unresolved_jobs(&history).is_empty());
}

#[test]
fn a_finished_shell_result_names_no_job() {
    let history = vec![
        ResponseItem::FunctionCall {
            call_id: "c1".into(),
            name: SHELL_TOOL.into(),
            arguments: r#"{"command":"ls"}"#.into(),
        },
        ResponseItem::FunctionCallOutput {
            call_id: "c1".into(),
            output: r#"{"stdout":"a\n","stderr":"","truncated":false}"#.into(),
            is_error: false,
            images: Vec::new(),
        },
    ];

    assert!(unresolved_jobs(&history).is_empty());
}
