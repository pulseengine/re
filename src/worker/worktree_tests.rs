use super::*;

fn sh(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A repository with one commit, and an empty directory beside it for worktrees.
fn repo(tag: &str) -> (PathBuf, PathBuf) {
    let base = std::env::temp_dir().join(format!("re-wt-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let (repo, parent) = (base.join("repo"), base.join("workers"));
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&parent).unwrap();
    sh(&repo, &["init", "-q", "-b", "main"]);
    for (k, v) in [
        ("user.name", "test"),
        ("user.email", "test@example.invalid"),
        ("commit.gpgsign", "false"),
    ] {
        sh(&repo, &["config", k, v]);
    }
    std::fs::write(repo.join("a.txt"), "one\n").unwrap();
    sh(&repo, &["add", "a.txt"]);
    sh(&repo, &["commit", "-q", "-m", "first"]);
    (repo, parent)
}

#[test]
fn names_are_branch_and_path_safe() {
    for ok in ["w1", "fix-ci-3", "a"] {
        assert!(valid_name(ok), "{ok}");
    }
    for bad in ["", "-x", "W1", "a/b", "..", "a b", "a.b", &"x".repeat(65)] {
        assert!(!valid_name(bad), "{bad:?}");
    }
}

#[tokio::test]
async fn the_parent_commits_what_the_worker_wrote_and_the_branch_outlives_the_worktree() {
    let (repo, parent) = repo("commit");
    let wt = Worktree::create(&repo, &parent, "w1", "main")
        .await
        .unwrap();
    assert_eq!(wt.branch, "re-worker/w1");
    std::fs::write(wt.path.join("a.txt"), "two\n").unwrap();
    std::fs::write(wt.path.join("new.txt"), "x\n").unwrap();
    let c = wt.commit("worker w1: edit").await.unwrap();
    let sha = c.sha.clone().unwrap();
    assert!(c.stat.contains("2 files changed"), "{}", c.stat);
    wt.remove(true).await.unwrap();
    assert!(!wt.path.exists());
    assert_eq!(sh(&repo, &["rev-parse", "re-worker/w1"]), sha);
    assert_eq!(sh(&repo, &["show", "re-worker/w1:new.txt"]), "x");
    assert_eq!(
        sh(&repo, &["show", "main:a.txt"]),
        "one",
        "main is untouched"
    );
}

#[tokio::test]
async fn a_worker_that_changed_nothing_leaves_no_commit_and_no_branch() {
    let (repo, parent) = repo("empty");
    let wt = Worktree::create(&repo, &parent, "w2", "main")
        .await
        .unwrap();
    let c = wt.commit("worker w2").await.unwrap();
    assert_eq!(c.sha, None);
    wt.remove(false).await.unwrap();
    let branches = sh(&repo, &["branch", "--list", "re-worker/*"]);
    assert!(branches.is_empty(), "{branches}");
}

#[tokio::test]
async fn worktrees_inside_the_repository_and_bad_names_are_refused() {
    let (repo, _) = repo("refuse");
    let e = Worktree::create(&repo, &repo, "w3", "main")
        .await
        .unwrap_err();
    assert!(e.to_string().contains("outside the repository"), "{e}");
    let parent = repo.parent().unwrap().join("workers");
    let e = Worktree::create(&repo, &parent, "../x", "main")
        .await
        .unwrap_err();
    assert!(e.to_string().contains("invalid name"), "{e}");
    let e = Worktree::create(&repo, &parent, "w4", "no-such-ref")
        .await
        .unwrap_err();
    assert!(e.to_string().contains("rev-parse"), "{e}");
}

#[tokio::test]
async fn git_dir_is_the_common_dir_even_from_a_worktree() {
    let (repo, parent) = repo("gitdir");
    let wt = Worktree::create(&repo, &parent, "w5", "main")
        .await
        .unwrap();
    let want = repo.canonicalize().unwrap().join(".git");
    assert_eq!(
        git_dir(&wt.path).await.unwrap().canonicalize().unwrap(),
        want
    );
    wt.remove(false).await.unwrap();
}
