// Probe: execute_edit_call across modes.
use std::sync::{Arc, Mutex};
use tidev_tools::builtin::edit::{EditMode, EditStore};
use tidev_tools::builtin::file::execute_edit_call;

async fn run(
    tmp: &tempfile::TempDir,
    name: &str,
    mode: EditMode,
    args: serde_json::Value,
    file: &str,
) {
    let result = execute_edit_call(
        tmp.path(),
        name,
        args,
        mode,
        &Arc::new(Mutex::new(EditStore::new())),
        true,
        false,
    )
    .await
    .unwrap();
    println!("== {name} ({})", mode.as_str());
    println!("OUTPUT:\n{}", result.output);
    println!(
        "FILE_CHANGES: {:?}",
        result
            .metadata
            .file_changes
            .iter()
            .map(|c| (
                &c.path,
                &c.operation,
                c.diff.as_deref().unwrap_or("").lines().count()
            ))
            .collect::<Vec<_>>()
    );
    println!(
        "FILE: {:?}",
        std::fs::read_to_string(tmp.path().join(file)).unwrap()
    );
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("a.txt"), "old\n").unwrap();

    run(
        &tmp,
        "apply_patch",
        EditMode::ApplyPatch,
        serde_json::json!({ "input": "*** Begin Patch\n*** Update File: a.txt\n@@\n-old\n+new\n*** End Patch\n" }),
        "a.txt",
    )
    .await;

    run(
        &tmp,
        "edit",
        EditMode::Sloppy,
        serde_json::json!({ "input": "*** Edit File: a.txt\n*** Find\nnew\n*** Replace\nnewer\n" }),
        "a.txt",
    )
    .await;
    run(
        &tmp,
        "edit",
        EditMode::Replace,
        serde_json::json!({ "path": "a.txt", "old_string": "newer", "new_string": "newest" }),
        "a.txt",
    )
    .await;

    run(
        &tmp,
        "edit",
        EditMode::Patch,
        serde_json::json!({ "path": "a.txt", "edits": [{ "op": "update", "diff": "@@\n-newest\n+final\n" }] }),
        "a.txt",
    )
    .await;
}
