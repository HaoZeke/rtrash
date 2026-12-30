//! `rtrash kits`: local bare repositories stand for the live remotes, so no
//! test needs a network.
#![cfg(unix)]

mod common;

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

const SECRET: &str = "s3cr3t-t0ken";

fn git(dir: &Path, args: &[&str]) -> String {
    let mut c = Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            c.env_remove(key);
        }
    }
    for who in ["AUTHOR", "COMMITTER"] {
        c.env(format!("GIT_{who}_NAME"), "Kit Test")
            .env(format!("GIT_{who}_EMAIL"), "kit@test.invalid");
    }
    let out = c
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "git {args:?}: {err}");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

/// Write `name` in the work tree `dir` and commit it.
fn commit(dir: &Path, name: &str, text: &str) -> String {
    write(&dir.join(name), text);
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", &format!("Change {name}")]);
    git(dir, &["rev-parse", "HEAD"])
}

/// A home, a remote `hub.git` with 2 commits on main, and a DIR to stage in.
struct Stage {
    root: PathBuf,
    home: PathBuf,
    hub: PathBuf,
    /// A work tree of the hub outside DIR.
    seed: PathBuf,
    dir: PathBuf,
}

impl Drop for Stage {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Stage {
    fn new(tag: &str) -> Stage {
        let root = fs::canonicalize(common::scratch_dir("kits", tag)).unwrap();
        let stage = Stage {
            home: root.join("home"),
            hub: root.join("remotes/hub.git"),
            seed: root.join("seed"),
            dir: root.join("staged"),
            root,
        };
        for dir in [&stage.home, &stage.seed, &stage.dir] {
            fs::create_dir_all(dir).unwrap();
        }
        stage.bare("hub");
        git(&stage.seed, &["init", "-q", "-b", "main"]);
        commit(&stage.seed, "a.txt", "one\n");
        commit(&stage.seed, "b.txt", "two\n");
        stage.publish("main");
        stage
    }

    fn bare(&self, name: &str) -> PathBuf {
        let path = self.root.join(format!("remotes/{name}.git"));
        fs::create_dir_all(&path).unwrap();
        git(&path, &["init", "-q", "--bare", "-b", "main"]);
        git(&path, &["config", "uploadpack.allowFilter", "true"]);
        path
    }

    /// Push HEAD of the seed to `branch` of the hub.
    fn publish(&self, branch: &str) {
        let to = format!("+HEAD:refs/heads/{branch}");
        git(&self.seed, &["push", "-q", self.hub.to_str().unwrap(), &to]);
    }

    /// A clone of the hub at `name` below DIR.
    fn clone(&self, name: &str) -> PathBuf {
        let to = self.dir.join(name);
        fs::create_dir_all(to.parent().unwrap()).unwrap();
        let (hub, to_text) = (self.hub.to_str().unwrap(), to.to_str().unwrap());
        git(&self.root, &["clone", "-q", hub, to_text]);
        to
    }

    /// The same with its refs in a reftable, when git has that format.
    fn reftable_clone(&self, name: &str) -> Option<PathBuf> {
        let to = self.dir.join(name);
        let mut c = Command::new("git");
        c.args(["clone", "-q", "--ref-format=reftable"]);
        let out = c.arg(&self.hub).arg(&to).output().unwrap();
        out.status.success().then_some(to)
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut c = common::rtrash(&self.home);
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("GIT_") {
                c.env_remove(key);
            }
        }
        c.env("XDG_STATE_HOME", self.home.join("state"))
            .env("RTRASH_TEST_KITS_REMOTES", self.root.join("remotes"))
            .env("RTRASH_TEST_STORES", self.root.join("stores"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .arg("kits")
            .args(args);
        c
    }

    /// Run on DIR with `--json` and no age limit.
    fn json(&self, args: &[&str]) -> (Output, Value) {
        let mut all = vec!["--json", "--older-than=0s"];
        all.extend(args);
        all.push(self.dir.to_str().unwrap());
        report(&mut self.command(&all))
    }

    /// The kits of a report that must end with status 0.
    fn kits(&self, args: &[&str]) -> Report {
        let (out, json) = self.json(args);
        assert!(out.status.success(), "{}", common::stderr_text(&out));
        Report {
            dir: self.dir.clone(),
            json,
        }
    }

    fn trash_names(&self) -> Vec<String> {
        let Ok(files) = fs::read_dir(self.home.join("xdg/Trash/files")) else {
            return Vec::new();
        };
        let mut names: Vec<String> = files
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }
}

fn report(c: &mut Command) -> (Output, Value) {
    let out = c.output().unwrap();
    let json = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
    (out, json)
}

struct Report {
    dir: PathBuf,
    json: Value,
}

impl Report {
    fn find(&self, name: &str) -> Option<&Value> {
        let path = self.dir.join(name);
        let kits = self.json["kits"].as_array().unwrap();
        kits.iter().find(|k| k["path"] == path.to_str().unwrap())
    }

    fn kit(&self, name: &str) -> &Value {
        self.find(name)
            .unwrap_or_else(|| panic!("no kit {name} in {:#}", self.json))
    }

    fn codes(&self, name: &str) -> Vec<&str> {
        let reasons = self.kit(name)["reasons"].as_array().unwrap();
        let mut codes: Vec<&str> = reasons
            .iter()
            .map(|r| r["code"].as_str().unwrap())
            .collect();
        codes.dedup();
        codes
    }

    fn assert_safe(&self, name: &str) {
        let kit = self.kit(name);
        assert_eq!(kit["verdict"], "safe", "{name}: {:#}", kit["reasons"]);
    }

    fn assert_refused(&self, name: &str, code: &str) {
        let kit = self.kit(name);
        assert_eq!(kit["verdict"], "refused", "{name}: {kit:#}");
        let codes = self.codes(name);
        assert!(
            codes.contains(&code),
            "{name}: {code} not in {:#}",
            kit["reasons"]
        );
    }

    /// The match kind and the remote branch that confirm `name` in a kit.
    fn evidence(&self, kit: &str, name: &str) -> (&str, &str) {
        let all = self.kit(kit)["evidence"].as_array().unwrap();
        let one = all.iter().find(|e| e["ref"] == name);
        let one = one.unwrap_or_else(|| panic!("no evidence for {name} in {all:#?}"));
        (
            one["match"].as_str().unwrap(),
            one["branch"].as_str().unwrap(),
        )
    }

    fn detail(&self, kit: &str) -> String {
        self.kit(kit)["reasons"].to_string()
    }
}

#[test]
fn a_stale_tracking_ref_does_not_hide_that_the_tip_is_live() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("stale");
    let kit = stage.clone("kit");
    let old = git(&kit, &["rev-parse", "refs/remotes/origin/main"]);
    commit(&kit, "c.txt", "three\n");
    git(&kit, &["push", "-q", "origin", "HEAD:main"]);
    git(&kit, &["update-ref", "refs/remotes/origin/main", &old]);
    let all = stage.kits(&[]);
    all.assert_safe("kit");
    assert_eq!(all.evidence("kit", "refs/heads/main"), ("exact", "main"));
    assert_eq!(all.kit("kit")["action"], "none");
    let targets = &all.kit("kit")["remotes"][0]["targets"];
    assert_eq!(targets[0]["branch"], "main");
    assert_eq!(
        targets[0]["head"],
        git(&kit, &["rev-parse", "HEAD"]).as_str()
    );
}

#[test]
fn a_tip_on_another_branch_is_not_confirmed() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("side");
    let kit = stage.clone("kit");
    commit(&kit, "c.txt", "three\n");
    git(&kit, &["push", "-q", "origin", "HEAD:refs/heads/side"]);
    git(&kit, &["push", "-q", "origin", "HEAD:refs/pull/1/head"]);
    let all = stage.kits(&[]);
    all.assert_refused("kit", "unconfirmed");
    stage.kits(&["--target=side"]).assert_safe("kit");
    let none = stage.kits(&["--target=gone"]);
    none.assert_refused("kit", "remote-failed");
}

#[test]
fn tracking_refs_and_tags_may_be_on_any_live_branch() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("anyref");
    git(&stage.seed, &["checkout", "-q", "-b", "side"]);
    let below = commit(&stage.seed, "s.txt", "s\n");
    commit(&stage.seed, "t.txt", "t\n");
    stage.publish("side");
    let kit = stage.clone("kit");
    git(&kit, &["tag", "-a", "-m", "v", "v1", &below]);
    let all = stage.kits(&[]);
    all.assert_safe("kit");
    let tip = ("exact", "side");
    assert_eq!(all.evidence("kit", "refs/remotes/origin/side"), tip);
    assert_eq!(all.evidence("kit", "refs/tags/v1"), tip);
    git(&kit, &["checkout", "-q", "--detach"]);
    commit(&kit, "u.txt", "u\n");
    git(&kit, &["tag", "local"]);
    git(&kit, &["checkout", "-q", "main"]);
    let all = stage.kits(&[]);
    assert_eq!(all.codes("kit"), ["unconfirmed"]);
    assert!(all.detail("kit").contains("refs/tags/local"));
}

#[test]
fn a_rewritten_commit_is_confirmed_by_its_tree() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("tree");
    let kit = stage.clone("kit");
    git(&kit, &["commit", "-q", "--amend", "-m", "Another subject"]);
    let all = stage.kits(&[]);
    all.assert_safe("kit");
    assert_eq!(all.evidence("kit", "refs/heads/main"), ("tree", "main"));
    let live = git(&stage.hub, &["rev-parse", "main"]);
    let evidence = all.kit("kit")["evidence"].as_array().unwrap();
    let head = evidence.iter().find(|e| e["ref"] == "HEAD").unwrap();
    assert_eq!(head["commit"], live.as_str());
    assert_ne!(head["local"], live.as_str());
    // The same subject over another tree is no proof.
    write(&kit.join("b.txt"), "changed\n");
    git(
        &kit,
        &["commit", "-q", "-a", "--amend", "-m", "Change b.txt"],
    );
    stage.kits(&[]).assert_refused("kit", "unconfirmed");
}

#[test]
fn every_ref_namespace_is_checked() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("refs");
    for name in ["refs/kit/heads/x", "refs/staged/x", "refs/other/x"] {
        let short = name.replace('/', "-");
        let kit = stage.clone(&short);
        git(&kit, &["update-ref", name, "HEAD~1"]);
        let bad = stage.clone(&format!("{short}-bad"));
        let tree = git(&bad, &["hash-object", "-w", "-t", "tree", "/dev/null"]);
        let lone = git(&bad, &["commit-tree", "-m", "x", &tree]);
        git(&bad, &["update-ref", name, &lone]);
    }
    let odd = stage.clone("blob");
    let blob = git(&odd, &["rev-parse", "HEAD:a.txt"]);
    git(&odd, &["update-ref", "refs/notes/x", &blob]);
    let root = stage.clone("root-tree");
    let tree = git(&root, &["rev-parse", "HEAD^{tree}"]);
    git(&root, &["update-ref", "refs/notes/x", &tree]);
    let all = stage.kits(&[]);
    for name in ["refs/kit/heads/x", "refs/staged/x", "refs/other/x"] {
        let short = name.replace('/', "-");
        all.assert_safe(&short);
        assert_eq!(all.evidence(&short, name), ("exact", "main"));
        let bad = format!("{short}-bad");
        assert_eq!(all.codes(&bad), ["unconfirmed"]);
        assert!(all.detail(&bad).contains(name));
    }
    all.assert_refused("blob", "unconfirmed");
    all.assert_safe("root-tree");
}

#[test]
fn stashes_detached_heads_and_linked_work_trees_are_checked() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("heads");
    let stash = stage.clone("stash");
    write(&stash.join("a.txt"), "first\n");
    git(&stash, &["stash", "push", "-q"]);
    write(&stash.join("a.txt"), "second\n");
    write(&stash.join("new.txt"), "new\n");
    git(&stash, &["stash", "push", "-q", "-u"]);

    let detached = stage.clone("detached");
    git(&detached, &["checkout", "-q", "--detach", "HEAD~1"]);
    let lost = stage.clone("detached-bad");
    git(&lost, &["checkout", "-q", "--detach"]);
    commit(&lost, "c.txt", "c\n");

    for name in ["linked", "linked-bad"] {
        let main = stage.clone(&format!("{name}/repo"));
        git(
            &main,
            &["worktree", "add", "-q", "--detach", "../tree", "HEAD~1"],
        );
    }
    commit(&stage.dir.join("linked-bad/tree"), "c.txt", "c\n");

    let all = stage.kits(&[]);
    all.assert_refused("stash", "unconfirmed");
    let detail = all.detail("stash");
    for name in ["refs/stash@{0}", "refs/stash@{1}", "refs/stash@{0}^3"] {
        assert!(detail.contains(name), "{name} not in {detail}");
    }
    all.assert_safe("detached");
    assert_eq!(all.codes("detached-bad"), ["unconfirmed"]);
    all.assert_safe("linked");
    assert_eq!(
        all.evidence("linked", "worktrees/tree/HEAD"),
        ("exact", "main")
    );
    assert!(all.detail("linked-bad").contains("worktrees/tree/HEAD"));
    // The repository cannot go without its work tree, nor the reverse.
    all.assert_refused("linked-bad/repo", "outside-work-tree");
    all.assert_refused("linked-bad/tree", "outside-repository");
}

/// Once the deletion of its file is stashed, the stash commit and its index
/// have the tree of a live commit, and only the entry still names the commit
/// it was made on.
#[test]
fn a_commit_left_only_as_the_base_of_a_stash_is_refused() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("stash-base");
    let kit = stage.clone("kit");
    commit(&kit, "only.txt", "only here\n");
    git(&kit, &["rm", "-q", "only.txt"]);
    git(&kit, &["stash", "push", "-q"]);
    git(&kit, &["reset", "-q", "--hard", "HEAD~1"]);
    let all = stage.kits(&[]);
    assert_eq!(all.codes("kit"), ["unconfirmed"]);
    assert_eq!(all.evidence("kit", "refs/stash@{0}"), ("tree", "main"));
    assert!(all.detail("kit").contains("refs/stash@{0}^1"));
}

/// Make a stash with the tree of HEAD in `kit`, on a commit that then is on
/// no branch.
fn stash_and_lose_base(kit: &Path) {
    commit(kit, "only.txt", "only here\n");
    git(kit, &["rm", "-q", "only.txt"]);
    git(kit, &["stash", "push", "-q"]);
    git(kit, &["reset", "-q", "--hard", "HEAD~1"]);
}

fn stash_on_a_lost_commit(stage: &Stage, name: &str) -> PathBuf {
    let kit = stage.clone(name);
    stash_and_lose_base(&kit);
    kit
}

#[test]
fn the_base_of_a_stash_is_checked_whatever_its_log_says() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("stash-log");
    let log = |kit: &Path| kit.join(".git/logs/refs/stash");
    fs::remove_file(log(&stash_on_a_lost_commit(&stage, "none"))).unwrap();
    write(&log(&stash_on_a_lost_commit(&stage, "empty")), "");
    let other = stash_on_a_lost_commit(&stage, "other");
    let line = fs::read_to_string(log(&other)).unwrap();
    let (tip, main) = ("refs/stash", "refs/remotes/origin/main");
    let [tip, main] = [tip, main].map(|r| git(&other, &["rev-parse", r]));
    write(&log(&other), &line.replace(&tip, &main));
    // git log shows no parent for a commit at the edge of a shallow clone.
    let shallow = stash_on_a_lost_commit(&stage, "shallow");
    let tip = git(&shallow, &["rev-parse", "refs/stash"]);
    write(&shallow.join(".git/shallow"), &format!("{tip}\n"));

    let all = stage.kits(&[]);
    for (name, base) in [
        ("none", "refs/stash^1"),
        ("empty", "refs/stash^1"),
        ("other", "refs/stash^1"),
        ("shallow", "refs/stash@{0}^1"),
    ] {
        assert_eq!(all.codes(name), ["unconfirmed"], "{name}");
        let refused = all.kit(name)["reasons"].as_array().unwrap();
        assert_eq!(refused.len(), 1, "{name}: {refused:#?}");
        assert!(all.detail(name).contains(base), "{name}: {refused:#?}");
        assert_eq!(all.evidence(name, "refs/stash"), ("tree", "main"));
    }
    // A stash on a live commit is safe without its log too.
    let good = stage.clone("good");
    write(&good.join("b.txt"), "stashed\n");
    git(&good, &["stash", "push", "-q"]);
    let live = git(&good, &["stash", "create"]);
    assert!(live.is_empty());
    git(
        &good,
        &["push", "-q", "origin", "refs/stash:refs/heads/kept"],
    );
    fs::remove_file(log(&good)).unwrap();
    let all = stage.kits(&["--target=main", "--target=kept"]);
    all.assert_safe("good");
    assert_eq!(all.evidence("good", "refs/stash^1"), ("exact", "main"));
}

#[test]
fn the_base_of_a_stash_is_checked_in_a_reftable_repository() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("stash-reftable");
    let clone = |name: &str| stage.reftable_clone(name);
    let (Some(log), Some(none), Some(_)) = (clone("log"), clone("none"), clone("clean")) else {
        common::skip("git has no reftable here; skipping");
        return;
    };
    stash_and_lose_base(&log);
    stash_and_lose_base(&none);
    git(&none, &["reflog", "expire", "--expire=now", "--all"]);
    let all = stage.kits(&[]);
    all.assert_safe("clean");
    for (name, base) in [("log", "refs/stash@{0}^1"), ("none", "refs/stash^1")] {
        assert_eq!(all.codes(name), ["unconfirmed"], "{name}");
        assert!(all.detail(name).contains(base), "{name}");
    }
}

#[test]
fn the_base_of_a_bundled_stash_is_checked() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("stash-bundle");
    let work = stage.root.join("work");
    fs::rename(stash_on_a_lost_commit(&stage, "work"), &work).unwrap();
    let base = git(&work, &["rev-parse", "refs/stash^1"]);
    let bundle = |name: &str, what: &[&str]| {
        let to = stage.dir.join(name);
        let mut args = vec!["bundle", "create", "-q", to.to_str().unwrap()];
        args.extend(what);
        git(&work, &args);
    };
    bundle("all.bundle", &["--all"]);
    bundle("part.bundle", &["refs/stash", "^main"]);
    bundle("less.bundle", &["refs/stash", &format!("^{base}")]);
    let hub = format!("--remote={}", stage.hub.display());
    let all = stage.kits(&[&hub]);
    for name in ["all.bundle", "part.bundle"] {
        assert_eq!(all.codes(name), ["unconfirmed"], "{name}");
        assert!(all.detail(name).contains("refs/stash^1"), "{name}");
        assert_eq!(all.evidence(name, "refs/stash"), ("tree", "main"));
        assert_eq!(all.evidence(name, "refs/stash^2"), ("tree", "main"));
    }
    assert_eq!(all.codes("less.bundle"), ["unconfirmed"]);
    assert!(all.detail("less.bundle").contains("refs/stash^1"));

    // Its base is live, but left out of the bundle.
    write(&work.join("b.txt"), "two\nmore\n");
    git(&work, &["stash", "push", "-q"]);
    bundle("good.bundle", &["refs/stash", "^main"]);
    // main gets a commit with the tree of the stash.
    write(&stage.seed.join("b.txt"), "two\nmore\n");
    commit(&stage.seed, "b.txt", "two\nmore\n");
    stage.publish("main");
    let all = stage.kits(&[&hub]);
    all.assert_safe("good.bundle");
    assert_eq!(
        all.evidence("good.bundle", "refs/stash^1"),
        ("exact", "main")
    );
}

/// Several threads fetch the history of one remote at once.
#[test]
fn bundles_checked_at_once_wait_for_their_shared_repository() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("bundles-at-once");
    let seed = &stage.seed;
    git(seed, &["checkout", "-q", "-b", "again"]);
    git(seed, &["commit", "-q", "--amend", "-m", "Rewritten"]);
    for n in 0..16 {
        let to = stage.dir.join(format!("{n}.bundle"));
        git(
            seed,
            &["bundle", "create", "-q", to.to_str().unwrap(), "again"],
        );
    }
    let hub = format!("--remote={}", stage.hub.display());
    for round in 0..8 {
        let state = format!(
            "--state-dir={}",
            stage.home.join(format!("s{round}")).display()
        );
        let all = stage.kits(&[&hub, &state]);
        for n in 0..16 {
            all.assert_safe(&format!("{n}.bundle"));
        }
    }
}

#[test]
fn a_bundle_is_checked_head_by_head() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("bundle");
    let seed = &stage.seed;
    let bundle = |name: &str, args: &[&str]| {
        let to = stage.dir.join(name);
        let mut all = vec!["bundle", "create", "-q", to.to_str().unwrap()];
        all.extend(args);
        git(seed, &all);
    };
    let base = git(seed, &["rev-parse", "main~1"]);
    bundle("exact.bundle", &["main"]);
    bundle("thin.bundle", &["main", &format!("^{base}")]);
    git(seed, &["checkout", "-q", "-b", "again"]);
    git(seed, &["commit", "-q", "--amend", "-m", "Rewritten"]);
    bundle("tree.bundle", &["again", &format!("^{base}")]);
    let v3 = stage.dir.join("v3.bundle");
    let v3 = v3.to_str().unwrap();
    git(
        seed,
        &["bundle", "create", "-q", "--version=3", v3, "again"],
    );
    git(seed, &["checkout", "-q", "-b", "lost"]);
    commit(seed, "c.txt", "c\n");
    bundle("unknown.bundle", &["main", "lost"]);
    commit(seed, "d.txt", "d\n");
    bundle("cut.bundle", &["lost", "^main"]);
    let whole = fs::read(stage.dir.join("cut.bundle")).unwrap();
    let cut = whole.windows(4).position(|w| w == b"PACK").unwrap() + 14;
    fs::write(stage.dir.join("cut.bundle"), &whole[..cut]).unwrap();
    let whole = fs::read(stage.dir.join("exact.bundle")).unwrap();
    fs::write(stage.dir.join("short.bundle"), &whole[..whole.len() - 30]).unwrap();
    fs::write(stage.dir.join("no.bundle"), "text\n").unwrap();

    let hub = format!("--remote={}", stage.hub.display());
    let all = stage.kits(&[&hub]);
    all.assert_safe("exact.bundle");
    let main = "refs/heads/main";
    assert_eq!(all.evidence("exact.bundle", main), ("exact", "main"));
    all.assert_safe("thin.bundle");
    assert_eq!(all.codes("short.bundle"), ["bundle-unreadable"]);
    for name in ["tree.bundle", "v3.bundle"] {
        all.assert_safe(name);
        assert_eq!(all.evidence(name, "refs/heads/again"), ("tree", "main"));
    }
    assert_eq!(all.codes("unknown.bundle"), ["unconfirmed"]);
    assert_eq!(all.evidence("unknown.bundle", main), ("exact", "main"));
    assert_eq!(
        all.codes("cut.bundle"),
        ["bundle-unreadable"],
        "{}",
        all.detail("cut.bundle")
    );
    assert_eq!(all.codes("no.bundle"), ["bundle-unreadable"]);
    stage.kits(&[]).assert_refused("exact.bundle", "no-remote");
}

/// What a case does to a clone of the hub, and the code it must get.
type Case = (&'static str, fn(&Stage, &Path), &'static str);

#[test]
fn unfinished_or_unknown_work_refuses_a_kit() {
    if !common::have_git() {
        return;
    }
    let cases: &[Case] = &[
        (
            "staged",
            |_, k| {
                write(&k.join("a.txt"), "x\n");
                git(k, &["add", "a.txt"]);
            },
            "uncommitted",
        ),
        (
            "unstaged",
            |_, k| write(&k.join("a.txt"), "x\n"),
            "uncommitted",
        ),
        (
            "deleted",
            |_, k| fs::remove_file(k.join("a.txt")).unwrap(),
            "uncommitted",
        ),
        (
            "untracked",
            |_, k| write(&k.join("d/new"), "x\n"),
            "untracked",
        ),
        (
            "ignored",
            |_, k| {
                write(&k.join(".git/info/exclude"), "*.log\n");
                write(&k.join("run.log"), "x\n");
            },
            "ignored-file",
        ),
        (
            "assumed",
            |_, k| {
                git(k, &["update-index", "--assume-unchanged", "a.txt"]);
                write(&k.join("a.txt"), "x\n");
            },
            "hidden-changes",
        ),
        (
            "skipped",
            |_, k| {
                git(k, &["update-index", "--skip-worktree", "a.txt"]);
                write(&k.join("a.txt"), "x\n");
            },
            "hidden-changes",
        ),
        (
            "merge",
            |_, k| write(&k.join(".git/MERGE_HEAD"), "x\n"),
            "in-progress",
        ),
        (
            "pick",
            |_, k| write(&k.join(".git/CHERRY_PICK_HEAD"), "x\n"),
            "in-progress",
        ),
        (
            "revert",
            |_, k| write(&k.join(".git/REVERT_HEAD"), "x\n"),
            "in-progress",
        ),
        (
            "bisect",
            |_, k| write(&k.join(".git/BISECT_LOG"), "x\n"),
            "in-progress",
        ),
        (
            "rebase",
            |_, k| write(&k.join(".git/rebase-merge/x"), "x\n"),
            "in-progress",
        ),
        (
            "am",
            |_, k| write(&k.join(".git/rebase-apply/x"), "x\n"),
            "in-progress",
        ),
        (
            "lock",
            |_, k| write(&k.join(".git/index.lock"), ""),
            "git-lock",
        ),
        (
            "ref-lock",
            |_, k| write(&k.join(".git/refs/heads/x.lock"), ""),
            "git-lock",
        ),
        (
            "note",
            |_, k| write(&k.join(".git/note.txt"), "x\n"),
            "other-file",
        ),
        (
            "lfs",
            |_, k| write(&k.join(".git/lfs/objects/x"), "x\n"),
            "lfs-objects",
        ),
        (
            "broken-ref",
            |_, k| write(&k.join(".git/refs/heads/x"), "x\n"),
            "git-error",
        ),
        (
            "lost-object",
            |_, k| {
                write(
                    &k.join(".git/refs/heads/x"),
                    &format!("{}\n", "1".repeat(40)),
                );
            },
            "missing-object",
        ),
        (
            "include",
            |_, k| {
                git(k, &["config", "include.path", "/nonexistent"]);
            },
            "config-include",
        ),
        (
            "empty",
            |_, k| {
                fs::remove_dir_all(k).unwrap();
                fs::create_dir(k).unwrap();
                git(k, &["init", "-q"]);
            },
            "empty-repository",
        ),
        (
            "local-remote",
            |_, k| {
                git(k, &["remote", "set-url", "origin", "/nonexistent/x.git"]);
            },
            "no-remote",
        ),
        (
            "bundle-remote",
            |_, k| {
                git(k, &["remote", "set-url", "origin", "../x.bundle"]);
            },
            "no-remote",
        ),
        (
            "git-link",
            |s, k| {
                fs::rename(k.join(".git/info"), s.root.join("info")).unwrap();
                std::os::unix::fs::symlink(s.root.join("info"), k.join(".git/info")).unwrap();
            },
            "git-link",
        ),
        (
            "pipe",
            |_, k| {
                let made = Command::new("mkfifo").arg(k.join(".git/pipe")).status();
                assert!(made.unwrap().success());
            },
            "special-file",
        ),
        (
            "trash",
            |_, k| write(&k.join(".Trash-1000/x"), "x\n"),
            "trash-inside",
        ),
    ];
    let stage = Stage::new("dirty");
    for (name, change, _) in cases {
        change(&stage, &stage.clone(name));
    }
    let fine = stage.clone("fine");
    write(&fine.join(".git/info/exclude"), "node_modules/\n");
    write(&fine.join("node_modules/x/index.js"), "x\n");
    let all = stage.kits(&[]);
    for (name, _, code) in cases {
        all.assert_refused(name, code);
    }
    all.assert_safe("fine");
}

#[test]
fn only_known_files_may_sit_beside_a_repository() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("beside");
    let new = |name: &str| {
        stage.clone(&format!("{name}/repo"));
        stage.dir.join(name)
    };
    write(&new("sidecars").join("HEAD.txt"), "x\n");
    write(&stage.dir.join("sidecars/logs/SHA256SUMS"), "x\n");
    for name in [
        "PROGRESS.md",
        "LJOS-NOTES.org",
        "LAND.md",
        "STATUS",
        "BASE.txt",
    ] {
        write(&stage.dir.join("sidecars").join(name), "x\n");
    }
    for name in ["TIP", "SHA256SUMS.old", "test.log", "test.log.zst"] {
        write(&stage.dir.join("sidecars").join(name), "x\n");
    }
    write(&new("large").join("BODY.md"), &"x".repeat((1 << 20) + 1));
    write(&new("loose").join("notes.txt"), "x\n");
    write(&new("blob").join("copy.txt"), "one\n");
    let patch = new("patch");
    let mail = git(&patch.join("repo"), &["format-patch", "--stdout", "HEAD~1"]);
    write(&patch.join("kit.mbox"), &(mail.clone() + "\n"));
    let wrong = mail.replacen(&mail[5..45], &"1".repeat(40), 1) + "\n";
    write(&new("wrong-patch").join("kit.mbox"), &wrong);
    let index = new("index");
    fs::copy(index.join("repo/.git/index"), index.join("HEAD.txt")).unwrap();
    let link = new("link");
    std::os::unix::fs::symlink("repo/a.txt", link.join("HEAD.txt")).unwrap();

    let all = stage.kits(&[]);
    all.assert_safe("sidecars");
    all.assert_safe("blob");
    all.assert_safe("patch");
    for name in ["large", "loose", "wrong-patch", "link"] {
        assert_eq!(all.codes(name), ["other-file"], "{name}");
        // The repository in it is a smaller kit.
        all.assert_safe(&format!("{name}/repo"));
    }
    assert_eq!(all.codes("index"), ["index-file"]);
    let more = stage.kits(&["--sidecar=*.txt", "--sidecar=logs/*"]);
    more.assert_safe("loose");
    more.assert_safe("sidecars");
}

/// Commits of every shape on main of the hub, and their patch file.
fn publish_series(stage: &Stage) -> String {
    let seed = &stage.seed;
    git(seed, &["config", "core.quotePath", "true"]);
    fs::write(seed.join("data.bin"), [0u8, 1, 2, 255].repeat(300)).unwrap();
    commit(
        seed,
        "sub dir/r\u{e9}sum\u{e9} x.txt",
        "one\ntwo\nthree\nfour\n",
    );
    git(
        seed,
        &["mv", "sub dir/r\u{e9}sum\u{e9} x.txt", "sub dir/plain.txt"],
    );
    git(seed, &["update-index", "--chmod=+x", "a.txt"]);
    git(seed, &["rm", "-q", "b.txt"]);
    git(
        seed,
        &[
            "commit",
            "-q",
            "-m",
            "Move r\u{e9}sum\u{e9}",
            "-m",
            "Why.\n---\n\nMore.",
        ],
    );
    git(seed, &["checkout", "-q", "-f"]);
    fs::write(seed.join("data.bin"), [0u8, 9, 2, 255].repeat(301)).unwrap();
    let long = format!("Change the data {}", "and a word ".repeat(9));
    git(seed, &["commit", "-q", "-a", "-m", &long]);
    // A file that becomes a link takes 2 sections, and a submodule has a
    // commit in place of a blob.
    fs::remove_file(seed.join("a.txt")).unwrap();
    std::os::unix::fs::symlink("data.bin", seed.join("a.txt")).unwrap();
    git(seed, &["add", "-A"]);
    let module = format!("160000,{},module", "1".repeat(40));
    git(seed, &["update-index", "--add", "--cacheinfo", &module]);
    git(seed, &["commit", "-q", "-m", "Change what a path is"]);
    write(&seed.join("empty"), "");
    write(
        &seed.join("deep/er/still/deeper/and/deeper/below/the/top/no-newline"),
        "x",
    );
    git(seed, &["add", "-A"]);
    git(seed, &["commit", "-q", "-m", "Add files"]);
    git(seed, &["commit", "-q", "--allow-empty", "-m", "Say more"]);
    stage.publish("main");
    let base = [
        "format-patch",
        "--stdout",
        "--always",
        "--base=HEAD~6",
        "HEAD~6",
    ];
    git(seed, &base) + "\n\n"
}

#[test]
fn a_patch_file_must_be_of_the_commits_it_names() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("patches");
    let mail = publish_series(&stage);
    let last = mail.rfind("\nFrom ").unwrap();
    let cases = [
        ("extra", mail.clone() + "A draft\n"),
        ("prose", format!("{}Subject: x\n\nA draft\n", &mail[..76])),
        ("stat", mail.replacen(" data.bin ", " a draft ", 1)),
        ("body", mail.replacen("Why.", "A draft.", 1)),
        ("subject", mail.replacen("Add files", "Add a draft", 1)),
        ("path", mail.replace("no-newline", "a-draft")),
        ("new-id", mail.replacen("..c1b0730", "..c1b0731", 1)),
        (
            "empty-commit",
            mail.replacen(&mail[5..45], &mail[last + 6..last + 46], 1),
        ),
    ];
    let level = ruzstd::encoding::CompressionLevel::Fastest;
    let zst = ruzstd::encoding::compress_to_vec(mail.as_bytes(), level);
    let put = |name: &str, text: &str| {
        assert!(name == "good" || text != mail, "{name}");
        stage.clone(&format!("{name}/repo"));
        write(&stage.dir.join(name).join("kit.mbox"), text);
    };
    put("good", &mail);
    fs::write(stage.dir.join("good/kit.mbox.zst"), &zst).unwrap();
    for (name, text) in &cases {
        put(name, text);
    }
    stage.clone("cut/repo");
    fs::write(stage.dir.join("cut/mbox.zst"), &zst[..zst.len() - 9]).unwrap();
    let plain = [
        "-c",
        "format.signature=",
        "format-patch",
        "--stdout",
        "-n",
        "-2",
    ];
    let seed = &stage.seed;
    stage.clone("tagged/repo");
    write(
        &stage.dir.join("tagged/kit.mbox"),
        &(git(seed, &plain) + "\n"),
    );
    // The last commit is empty, so its base follows its message.
    stage.clone("based/repo");
    let based = ["format-patch", "--stdout", "--base=HEAD~1", "-1"];
    write(&stage.dir.join("based/kit.mbox"), &git(seed, &based));

    let all = stage.kits(&[]);
    all.assert_safe("good");
    all.assert_safe("tagged");
    all.assert_safe("based");
    for (name, _) in &cases {
        assert_eq!(all.codes(name), ["other-file"], "{name}");
    }
    assert_eq!(all.codes("cut"), ["other-file"]);
}

/// A kit of a bundle and its patch file has no repository to read trees
/// from, so they come from the remote.
#[test]
fn a_patch_file_beside_a_bundle_is_checked() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("bundle-patches");
    let mail = publish_series(&stage);
    let pack = |name: &str, mail: &str| {
        let kit = stage.dir.join(name);
        write(&kit.join("kit.mbox"), mail);
        let to = kit.join("kit.bundle");
        let to = to.to_str().unwrap();
        git(&stage.seed, &["bundle", "create", "-q", to, "HEAD~6..main"]);
    };
    pack("exact", &mail);
    pack("edited", &mail.replacen("..c1b0730", "..c1b0731", 1));
    let remote = stage.hub.to_str().unwrap();
    let all = stage.kits(&["--remote", remote]);
    all.assert_safe("exact");
    assert_eq!(all.codes("edited"), ["other-file"]);
    // The hub gets the same trees in commits of its own.
    git(&stage.seed, &["branch", "kit"]);
    let env = "GIT_COMMITTER_DATE=2001-01-01T00:00:00Z";
    let change = format!("env {env} git commit -q --amend --allow-empty --no-edit");
    git(&stage.seed, &["rebase", "-q", "--exec", &change, "HEAD~6"]);
    stage.publish("main");
    let all = stage.kits(&["--remote", remote]);
    assert_eq!(all.evidence("exact", "refs/heads/main").0, "tree");
    all.assert_safe("exact");
    assert_eq!(all.codes("edited"), ["other-file"]);
}

#[test]
fn a_file_with_the_content_of_a_bundled_blob_is_known() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("bundled");
    for name in ["same", "other"] {
        let to = stage.dir.join(name).join("kit.bundle");
        fs::create_dir_all(to.parent().unwrap()).unwrap();
        git(
            &stage.seed,
            &["bundle", "create", "-q", to.to_str().unwrap(), "main"],
        );
    }
    write(&stage.dir.join("same/b.txt"), "two\n");
    write(&stage.dir.join("other/b.txt"), "not two\n");
    let all = stage.kits(&["--remote", stage.hub.to_str().unwrap()]);
    all.assert_safe("same");
    assert_eq!(all.codes("other"), ["other-file"]);
    // A bundle in a refused directory is no kit of its own.
    assert!(all.find("other/kit.bundle").is_none());
}

/// The tree of a commit in a thin bundle can be a delta of a tree that the
/// bundle leaves out, so only the commit itself can be read from it.
#[test]
fn a_thin_bundle_whose_tree_is_a_delta_is_checked() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("delta");
    let seed = &stage.seed;
    for n in 0..200 {
        write(&seed.join(format!("many/{n}.txt")), &format!("file {n}\n"));
    }
    commit(seed, "c.txt", "many\n");
    commit(seed, "many/7.txt", "changed\n");
    git(seed, &["push", "-q", stage.hub.to_str().unwrap(), "main"]);
    git(seed, &["checkout", "-q", "-b", "again"]);
    git(seed, &["commit", "-q", "--amend", "-m", "Rewritten"]);
    for name in ["alone.bundle", "same/kit.bundle", "other/kit.bundle"] {
        let to = stage.dir.join(name);
        fs::create_dir_all(to.parent().unwrap()).unwrap();
        let to = to.to_str().unwrap();
        git(seed, &["bundle", "create", "-q", to, "again", "^main~1"]);
    }
    let whole = fs::read(stage.dir.join("alone.bundle")).unwrap();
    assert!(whole.len() < 1500, "the tree is whole in {}", whole.len());
    write(&stage.dir.join("same/7.txt"), "changed\n");
    write(&stage.dir.join("other/7.txt"), "not there\n");

    let hub = format!("--remote={}", stage.hub.display());
    for cached in [false, true] {
        let all = stage.kits(&[&hub]);
        for name in ["alone.bundle", "same"] {
            all.assert_safe(name);
            assert_eq!(all.kit(name)["cached"], cached);
        }
        let head = all.evidence("alone.bundle", "refs/heads/again");
        assert_eq!(head, ("tree", "main"));
        assert_eq!(all.codes("other"), ["other-file"]);
    }
}

/// A run with a git first on PATH that runs the shell line `first` before
/// the real one.
fn with_git(stage: &Stage, first: &str, args: &[&str]) -> Command {
    use std::os::unix::fs::PermissionsExt;
    let bin = stage.root.join("bin");
    let path = std::env::var("PATH").unwrap();
    let script = format!("#!/bin/sh\n{first}\nPATH='{path}' exec git \"$@\"\n");
    write(&bin.join("git"), &script);
    fs::set_permissions(bin.join("git"), fs::Permissions::from_mode(0o755)).unwrap();
    let mut c = stage.command(&["--json", "--older-than=0s"]);
    c.args(args)
        .arg(&stage.dir)
        .env("PATH", format!("{}:{path}", bin.display()));
    c
}

/// The report of a run and the arguments of each git it started.
fn counted(stage: &Stage, args: &[&str]) -> (Value, Vec<String>) {
    let calls = stage.root.join("calls");
    write(&calls, "");
    let note = format!("echo \"$*\" >> '{}'", calls.display());
    let (out, json) = report(&mut with_git(stage, &note, args));
    assert!(out.status.success(), "{}", common::stderr_text(&out));
    let calls = fs::read_to_string(&calls).unwrap();
    (json, calls.lines().map(str::to_string).collect())
}

/// A run over kits that did not change asks the remote and runs no other git.
#[test]
fn a_cached_run_starts_git_once() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("cost");
    for n in 0..5 {
        stage.clone(&format!("kit{n}"));
    }
    counted(&stage, &[]);
    let (json, calls) = counted(&stage, &[]);
    assert_eq!(json["totals"]["cached"], 5);
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert!(calls[0].contains("ls-remote"), "{calls:?}");
}

/// The reasons before it fill the list of the report, so only a count tells
/// of the one that keeps git out.
#[test]
fn a_reason_past_the_most_that_are_listed_still_keeps_git_out() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("past-the-cap");
    let store = stage.root.join("stores/x");
    let fill = |kit: &Path| {
        for n in 0..40 {
            let path = std::ffi::CString::new(kit.join(format!("p{n}")).to_str().unwrap()).unwrap();
            // SAFETY: `path` is NUL-terminated.
            assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        }
    };
    let config = |kit: &Path, text: &str| {
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(kit.join(".git/config"))
            .unwrap();
        file.write_all(text.as_bytes()).unwrap();
    };
    let include = "[include]\n\tpath = other\n".to_string();
    let link = format!("[core]\n\texcludesFile = {}\n", store.display());
    let unread = "[core]\n\texcludesFile = \"a;b\"\n".to_string();
    let stops = [("include", include), ("link", link), ("unread", unread)];
    for (name, text) in &stops {
        // The repository in it is a kit of its own, and git is asked in the
        // one around it whether that tracks the inner one.
        let kit = stage.clone(name);
        stage.clone(&format!("{name}/inner"));
        fill(&kit);
        config(&kit, text);
    }
    let full = stage.clone("full");
    stage.clone("full/inner");
    fill(&full);

    // A verdict with a passing failure is not kept, so `unread` is new twice.
    for kept in [false, true] {
        let (json, calls) = counted(&stage, &[]);
        let dir = stage.dir.clone();
        let all = Report { dir, json };
        let runs_in = |kit: &str| {
            let place = format!("{}/", stage.dir.join(kit).join(".git").display());
            let calls = calls.iter().map(|c| c.replace(' ', "/ "));
            calls.filter(|c| c.contains(&place)).count()
        };
        for (name, _) in &stops {
            assert_eq!(runs_in(name), 0, "{name}: {calls:#?}");
            assert_eq!(all.codes(name), ["special-file", "more"], "{name}");
            assert_eq!(all.kit(name)["reasons"].as_array().unwrap().len(), 41);
            assert!(all.detail(name).contains("\"1 more reasons\""));
            assert_eq!(all.kit(name)["cached"], kept && *name != "unread");
            let inner = format!("{name}/inner");
            assert_eq!(all.codes(&inner), ["enclosing-repository"], "{inner}");
            assert!(all.detail(&inner).contains("cannot be asked"), "{inner}");
        }
        // 40 reasons that say nothing of git do not keep it out.
        assert_eq!(all.kit("full")["cached"], kept);
        assert!(kept || runs_in("full") > 0, "{calls:#?}");
        all.assert_safe("full/inner");
    }
}

/// The verdict of a kit that is given up comes from no check, and git is not
/// asked in that kit whether it tracks the one in it.
#[test]
fn a_kit_that_is_given_up_keeps_git_out() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("given-up");
    stage.clone("outer");
    stage.clone("outer/inner");
    let calls = stage.root.join("calls");
    let first = format!(
        "echo \"$*\" >> '{}'\ncase \"$*\" in *'/outer '*status*) sleep 4 ;; esac",
        calls.display()
    );
    let mut cuts = 0;
    let all = loop {
        write(&calls, "");
        let mut run = with_git(&stage, &first, &["--time-budget=2s"]);
        let (out, json) = report(run.env("RAYON_NUM_THREADS", "1"));
        if out.status.success() {
            let dir = stage.dir.clone();
            break Report { dir, json };
        }
        assert_eq!(out.status.code(), Some(3), "{}", common::stderr_text(&out));
        cuts += 1;
        assert!(cuts < 10, "{json:#}");
    };
    assert_eq!(all.codes("outer"), ["time-budget"]);
    assert_eq!(all.codes("outer/inner"), ["enclosing-repository"]);
    assert!(all.detail("outer/inner").contains("cannot be asked"));
    let calls = fs::read_to_string(&calls).unwrap();
    let outer = stage.dir.join("outer").display().to_string();
    let mut in_outer = calls
        .lines()
        .filter(|c| c.contains(&format!("{outer} ")) || c.contains(&format!("{outer}/.git")));
    assert_eq!(in_outer.next(), None);
}

/// A kit of 2 clones and 3 bundles, with 2 remotes that have none of them.
/// `known` has only copies of files that the first clone has.
#[test]
fn the_loose_files_of_a_kit_are_hashed_once() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("hash-once");
    let mut args: Vec<String> = Vec::new();
    for name in ["e1", "e2"] {
        let empty = stage.bare(name);
        git(
            &stage.seed,
            &[
                "push",
                "-q",
                empty.to_str().unwrap(),
                "main~1:refs/heads/main",
            ],
        );
        args.push(format!("--remote={}", empty.display()));
    }
    args.push(format!("--remote={}", stage.hub.display()));
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let kit = |name: &str| {
        stage.clone(&format!("{name}/one"));
        stage.clone(&format!("{name}/two"));
        for n in 0..3 {
            commit(&stage.seed, "n.txt", &format!("{name} {n}\n"));
            let to = stage.dir.join(format!("{name}/{n}.bundle"));
            let to = to.to_str().unwrap();
            git(&stage.seed, &["bundle", "create", "-q", to, "main"]);
        }
        stage.publish("main");
        write(&stage.dir.join(name).join("b.txt"), "two\n");
    };
    let hashed = |calls: &[String]| calls.iter().filter(|c| c.contains("hash-object")).count();
    let unpacked = |calls: &[String]| {
        let whole = calls.iter().filter(|c| c.contains("unpack-objects -q"));
        whole.count()
    };

    kit("known");
    let (json, calls) = counted(&stage, &args);
    let dir = stage.dir.clone();
    Report { dir, json }.assert_safe("known");
    assert_eq!((hashed(&calls), unpacked(&calls)), (1, 0), "{calls:#?}");

    fs::remove_dir_all(stage.dir.join("known")).unwrap();
    kit("other");
    write(&stage.dir.join("other/c.txt"), "in no commit\n");
    write(&stage.dir.join("other/n.txt"), "other 1\n");
    let (json, calls) = counted(&stage, &args);
    let dir = stage.dir.clone();
    let all = Report { dir, json };
    let reasons = all.kit("other")["reasons"].as_array().unwrap();
    assert_eq!(reasons.len(), 1, "{reasons:#?}");
    assert_eq!(reasons[0]["detail"], "c.txt");
    assert_eq!(hashed(&calls), 1, "{calls:#?}");

    // With no confirmed commit there is nothing to compare.
    commit(&stage.seed, "n.txt", "not pushed\n");
    fs::remove_dir_all(stage.dir.join("other")).unwrap();
    let to = stage.dir.join("none/kit.bundle");
    write(&stage.dir.join("none/c.txt"), "in no commit\n");
    let to = to.to_str().unwrap();
    git(&stage.seed, &["bundle", "create", "-q", to, "main"]);
    let (json, calls) = counted(&stage, &args);
    let dir = stage.dir.clone();
    let all = Report { dir, json };
    assert_eq!(all.codes("none"), ["unconfirmed", "other-file"]);
    assert_eq!(hashed(&calls), 0, "{calls:#?}");
}

/// The objects of a bundle are for the checks of the run alone.
#[test]
fn unpacked_bundles_leave_the_state_directory() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("unpacked");
    let kit = stage.dir.join("kit");
    fs::create_dir(&kit).unwrap();
    let to = kit.join("kit.bundle");
    let to = to.to_str().unwrap();
    git(&stage.seed, &["bundle", "create", "-q", to, "main"]);
    write(&kit.join("b.txt"), "two\n");
    let state = stage.root.join("kept");
    let names = || {
        let names = fs::read_dir(&state).unwrap();
        names
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| {
                !["lock-", "verdicts-", "remote-"]
                    .iter()
                    .any(|p| n.starts_with(p))
            })
            .collect::<Vec<_>>()
    };
    let hub = format!("--remote={}", stage.hub.display());
    let at = format!("--state-dir={}", state.display());
    let stop = |place: &str| {
        let run = paused(&stage, place, &["--time-budget=10m", &hub, &at]);
        (names(), run)
    };
    // A run that is killed leaves them for the next one to remove.
    let (left, (mut run, mark)) = stop("blobs");
    assert_eq!(left.len(), 1, "{left:?}");
    run.kill().unwrap();
    run.wait().unwrap();
    fs::remove_file(mark).unwrap();
    assert_eq!(names(), left);
    // Earlier builds kept theirs.
    write(&state.join("bundles-40.git/objects/00/11"), "");
    stage.kits(&[&hub, &at]).assert_safe("kit");
    assert_eq!(names(), Vec::<String>::new());
}

/// Take the lock that `global_state` of `tests/cli.rs` takes, until the file
/// is closed: a mount here must not show up in a test there.
#[cfg(target_os = "linux")]
fn global_state() -> fs::File {
    use std::os::unix::io::AsRawFd;
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"));
    fs::create_dir_all(dir).unwrap();
    let path = dir.join("rtrash-global-state.lock");
    let mut open = fs::OpenOptions::new();
    let open = open.create(true).truncate(false).read(true).write(true);
    let file = open.open(&path).unwrap();
    // SAFETY: an open descriptor; flock blocks until no other holds it.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
    assert_eq!(rc, 0, "flock {}", path.display());
    file
}

#[cfg(target_os = "linux")]
fn as_root(args: &[&str]) -> bool {
    // SAFETY: geteuid has no preconditions.
    let sudo: &[&str] = match unsafe { libc::geteuid() } {
        0 => &[],
        _ => &["sudo", "-n"],
    };
    let all = [sudo, args].concat();
    let out = Command::new(all[0]).args(&all[1..]).output();
    out.is_ok_and(|o| o.status.success())
}

/// Bind mounts, undone when dropped.
#[cfg(target_os = "linux")]
struct Binds(Vec<PathBuf>);

#[cfg(target_os = "linux")]
impl Drop for Binds {
    fn drop(&mut self) {
        for at in &self.0 {
            as_root(&["umount", "-l", at.to_str().unwrap()]);
        }
    }
}

/// A bind mount is on the device of the state directory, so only its mount id
/// tells that its files are not ours.
#[cfg(target_os = "linux")]
#[test]
fn a_bind_mount_in_the_state_directory_keeps_its_files() {
    if !common::have_git() {
        return;
    }
    let _global = global_state();
    let stage = Stage::new("bind-clear");
    let kit = stage.dir.join("kit");
    fs::create_dir(&kit).unwrap();
    let to = kit.join("kit.bundle");
    let to = to.to_str().unwrap();
    git(&stage.seed, &["bundle", "create", "-q", to, "main"]);
    write(&kit.join("b.txt"), "two\n");
    let state = stage.root.join("kept");
    let names = |dir: &Path| {
        let names = fs::read_dir(dir).unwrap();
        let names = names.map(|e| e.unwrap().file_name().into_string().unwrap());
        names.collect::<Vec<_>>()
    };
    let hub = format!("--remote={}", stage.hub.display());
    let at = format!("--state-dir={}", state.display());
    let run = || stage.kits(&["--no-cache", &hub, &at]).assert_safe("kit");
    run();
    let all = names(&state);
    let key = all.iter().find_map(|n| n.strip_prefix("lock-")).unwrap();
    let unpacked = state.join(format!("unpacked-{key}"));

    let mut binds = Binds(Vec::new());
    let mut kept = Vec::new();
    for (from, to) in [
        ("old", state.join("bundles-40.git")),
        ("new", unpacked.join("mount")),
    ] {
        let from = stage.root.join(from);
        kept.push(from.join("keep"));
        write(&from.join("keep"), "not of rtrash\n");
        fs::create_dir_all(&to).unwrap();
        let (from, at) = (from.to_str().unwrap(), to.to_str().unwrap());
        if !as_root(&["mount", "--bind", from, at]) {
            common::skip("no bind mount can be made here; skipping");
            return;
        }
        binds.0.push(to);
    }
    let linked = stage.root.join("linked");
    kept.push(linked.join("keep"));
    write(&linked.join("keep"), "not of rtrash\n");
    let link = state.join("bundles-64.git");
    std::os::unix::fs::symlink(&linked, &link).unwrap();

    run();
    let lost = || kept.iter().filter(|k| !k.exists()).collect::<Vec<_>>();
    assert_eq!(lost(), Vec::<&PathBuf>::new());
    assert!(fs::symlink_metadata(&link).is_err(), "the link stays");
    // What the run unpacked itself is gone all the same.
    assert_eq!(names(&unpacked), ["mount"]);

    drop(binds);
    run();
    assert_eq!(lost(), Vec::<&PathBuf>::new());
    let mut left = names(&state);
    left.retain(|n| n.starts_with("unpacked-") || n.starts_with("bundles-"));
    assert_eq!(left, Vec::<String>::new());
}

/// The answer of the scan can be as old as the scan is long, so the removal
/// asks the remote again: once for all of its kits.
#[test]
fn a_removal_asks_each_remote_once_more() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("ask-again");
    for n in 0..5 {
        stage.clone(&format!("kit{n}"));
    }
    let (json, calls) = counted(&stage, &["--trash"]);
    assert_eq!(json["totals"]["trashed"], 5);
    let asked = calls.iter().filter(|c| c.contains("ls-remote")).count();
    assert_eq!(asked, 2, "{calls:?}");
}

#[test]
fn a_kit_bound_to_a_place_outside_it_is_refused() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("bound");
    let away = stage.clone("away");
    let tree = stage.root.join("elsewhere");
    git(
        &away,
        &["worktree", "add", "-q", "--detach", tree.to_str().unwrap()],
    );
    let owned = stage.dir.join("owned");
    git(
        &stage.seed,
        &["worktree", "add", "-q", "--detach", owned.to_str().unwrap()],
    );
    let moved = stage.clone("core-worktree");
    git(
        &moved,
        &["config", "core.worktree", stage.seed.to_str().unwrap()],
    );
    let lender = stage.clone("lender");
    let borrower = stage.dir.join("borrower");
    let (from, to) = (lender.to_str().unwrap(), borrower.to_str().unwrap());
    git(&stage.root, &["clone", "-q", "--shared", from, to]);
    git(
        &borrower,
        &["remote", "set-url", "origin", stage.hub.to_str().unwrap()],
    );

    let all = stage.kits(&[]);
    all.assert_refused("away", "outside-work-tree");
    all.assert_refused("owned", "outside-repository");
    all.assert_refused("core-worktree", "outside-work-tree");
    assert_eq!(all.codes("lender"), ["borrowed-objects"]);
    all.assert_safe("borrower");
}

#[test]
fn a_held_kit_is_refused() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("held");
    let kit = stage.clone("kit");
    let mut sleep = Command::new("sleep")
        .arg("600")
        .current_dir(kit.join(".git"))
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let args = ["--json", "--older-than=0s", stage.dir.to_str().unwrap()];
    let held = stage.kits(&[]);
    let moved = stage.json(&["--trash"]);
    sleep.kill().unwrap();
    sleep.wait().unwrap();
    if cfg!(any(target_os = "linux", target_os = "macos")) {
        held.assert_refused("kit", "in-use");
        assert_eq!(moved.1["totals"]["trashed"], 0);
        assert!(kit.is_dir());
    }
    let mut c = stage.command(&args);
    let (_, unsure) = report(c.env("RTRASH_TEST_PARTIAL", "kit"));
    assert_eq!(unsure["kits"][0]["reasons"][0]["code"], "holder-check");
}

/// The remote is asked again before the move, which gives a process time to
/// open the kit.
#[test]
fn a_process_that_comes_after_the_last_ask_keeps_the_kit() {
    if !common::have_git() || !cfg!(any(target_os = "linux", target_os = "macos")) {
        return;
    }
    let stage = Stage::new("late-holder");
    let kit = stage.clone("kit");
    let run = paused(&stage, "holders", &[]);
    let mut sleep = Command::new("sleep")
        .arg("600")
        .current_dir(kit.join(".git"))
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let (out, all) = go_on(&stage, run);
    sleep.kill().unwrap();
    sleep.wait().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(all.codes("kit"), ["in-use"]);
    assert_eq!(all.kit("kit")["action"], "failed");
    assert!(kit.is_dir());
}

/// A plain user cannot inspect the processes of others, and some always
/// run. They are counted once and refuse nothing.
#[test]
fn a_process_of_another_user_refuses_no_kit() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("others");
    stage.clone("one");
    stage.clone("two");
    let dir = stage.dir.to_str().unwrap();
    let args = ["--json", "--older-than=0s", "--trash", dir];

    // The processes of this machine: the first one is another user's here.
    let (out, json) = report(&mut stage.command(&["--json", "--older-than=0s", dir]));
    assert_eq!(json["totals"]["safe"], 2, "{json:#}");
    if cfg!(target_os = "linux") && fs::read_dir("/proc/1/fd").is_err() {
        assert!(json["unreadable"].as_u64().unwrap() > 0);
        let said = common::stderr_text(&out);
        assert_eq!(said.matches("could not be inspected").count(), 1, "{said}");
    }

    if cfg!(target_os = "linux") {
        // A /proc that cannot be listed says nothing about any kit.
        let mut c = stage.command(&args);
        let (_, json) = report(c.env("RTRASH_TEST_PROC", stage.root.join("no-proc")));
        for kit in json["kits"].as_array().unwrap() {
            assert_eq!(kit["reasons"][0]["code"], "holder-check");
            assert_eq!(kit["action"], "none");
        }
        // 2 processes that this user may not inspect.
        for pid in ["4100001", "4100002"] {
            write(&stage.root.join("proc").join(pid).join("denied"), "");
        }
        let mut c = stage.command(&args);
        let (out, json) = report(c.env("RTRASH_TEST_PROC", stage.root.join("proc")));
        let said = common::stderr_text(&out);
        assert!(out.status.success(), "{said}");
        assert_eq!(json["unreadable"], 2);
        assert_eq!(json["totals"]["trashed"], 2, "{json:#}");
        assert_eq!(
            said.matches("2 processes could not be inspected").count(),
            1,
            "{said}"
        );
    }
}

/// A clone from a path shares its objects by hard link, so the purge of one
/// clone changes the ctime of files in the other.
#[test]
fn a_purge_leaves_the_age_and_verdict_of_a_clone_that_shares_objects() {
    use std::os::unix::fs::MetadataExt;
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("shared-objects");
    let stays = stage.clone("stays");
    stage.clone("goes");
    let object = |dir: &Path| {
        let oid = git(dir, &["rev-parse", "main"]);
        dir.join(".git/objects").join(&oid[..2]).join(&oid[2..])
    };
    let object = object(&stays);
    let links = || fs::metadata(&object).unwrap().nlink();
    let before = links();
    assert!(before > 2, "the clones share no objects");
    let keep = stage.root.join("keep");
    write(&keep, "stays\n");
    let first = stage.kits(&["--trash", "--purge", "--keep-from", keep.to_str().unwrap()]);
    assert_eq!(first.kit("goes")["action"], "purged");
    assert_eq!(links(), before - 1);
    let second = stage.kits(&[]);
    second.assert_safe("stays");
    assert_eq!(second.kit("stays")["cached"], true);
    assert_eq!(second.kit("stays")["newest"], first.kit("stays")["newest"]);
}

#[test]
fn a_young_kit_is_refused() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("young");
    stage.clone("kit");
    let dir = stage.dir.to_str().unwrap();
    let (_, json) = report(&mut stage.command(&["--json", dir]));
    assert_eq!(json["kits"][0]["reasons"][0]["code"], "young");
    stage.kits(&[]).assert_safe("kit");
}

#[test]
fn the_keep_lists_cover_at_below_and_above() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("keep");
    for name in ["at", "in/below", "above", "free"] {
        stage.clone(name);
    }
    let list = stage.root.join("keep.txt");
    let abs = stage.dir.join("at");
    write(
        &list,
        &format!("# note\n\n{}\nin\nabove/a.txt\r\n", abs.display()),
    );
    let from = format!("--keep-from={}", list.display());
    let all = stage.kits(&[&from]);
    for name in ["at", "in", "in/below", "above"] {
        assert_eq!(all.codes(name), ["keep-from"], "{name}");
    }
    all.assert_safe("free");
    assert_eq!(
        stage.json(&["--keep-from=/nonexistent"]).0.status.code(),
        Some(1)
    );

    let config = stage.home.join(".config/rtrash");
    let line = stage.dir.join("free");
    write(&config.join("keep"), &format!("{}\n", line.display()));
    let paths = format!(
        "[\"{}/a?\", \"{}/a.txt\"]",
        stage.dir.display(),
        stage.dir.join("above").display()
    );
    write(
        &config.join("config.toml"),
        &format!("[protect]\npaths = {paths}\n"),
    );
    let all = stage.kits(&[]);
    assert_eq!(all.codes("free"), ["keep-file"]);
    assert_eq!(all.codes("at"), ["protected"]);
    assert_eq!(all.codes("above"), ["protected"]);
    all.assert_safe("in");
}

#[test]
fn a_refused_entry_is_searched_down_to_the_depth() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("depth");
    stage.clone("top/mid/kit");
    stage.clone("top/mid/deep/kit");
    write(&stage.dir.join("top/notes"), "x\n");
    write(&stage.dir.join("top/mid/deep/notes"), "x\n");
    write(&stage.dir.join("plain/file"), "x\n");
    let all = stage.kits(&[]);
    all.assert_refused("top", "other-file");
    all.assert_refused("top/mid", "other-file");
    all.assert_safe("top/mid/kit");
    all.assert_refused("top/mid/deep", "other-file");
    assert!(all.find("top/mid/deep/kit").is_none());
    assert_eq!(all.json["totals"]["other_entries"], 1);
    stage.kits(&["--depth=4"]).assert_safe("top/mid/deep/kit");
    let one = stage.kits(&["--depth=1"]);
    assert_eq!(one.json["totals"]["kits"], 1);
}

#[test]
fn what_a_repository_around_it_tracks_is_no_kit_of_its_own() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("around");
    let outer = stage.clone("outer");
    let bundle = outer.join("tracked/kit.bundle");
    fs::create_dir(outer.join("tracked")).unwrap();
    git(
        &stage.seed,
        &["bundle", "create", "-q", bundle.to_str().unwrap(), "main"],
    );
    commit(&outer, "c.txt", "c\n");
    fs::create_dir(outer.join("loose")).unwrap();
    fs::copy(&bundle, outer.join("loose/kit.bundle")).unwrap();
    let all = stage.kits(&["--remote", stage.hub.to_str().unwrap()]);
    all.assert_refused("outer", "unconfirmed");
    assert_eq!(all.codes("outer/tracked"), ["enclosing-repository"]);
    all.assert_safe("outer/loose");
}

#[test]
fn a_hold_marker_keeps_all_that_is_around_and_below_it() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("hold");
    for name in ["top/a/kit", "top/b/kit", "free/kit", "own/kit"] {
        stage.clone(name);
    }
    write(&stage.dir.join("top/a/Keep.TXT"), "x\n");
    write(&stage.dir.join("own/WAIT-1"), "x\n");
    // Neither a directory nor a branch is a marker.
    fs::create_dir(stage.dir.join("KEEP.md")).unwrap();
    git(&stage.dir.join("free/kit"), &["branch", "HOLD.md"]);
    let held = ["top", "top/a", "top/a/kit"];
    let check = |args: &[&str], held: &[&str], free: &[&str]| {
        let all = stage.kits(args);
        for name in held {
            assert_eq!(all.codes(name), ["hold-marker"], "{name} {args:?}");
        }
        free.iter().for_each(|name| all.assert_safe(name));
    };
    check(&["--sidecar=*"], &held, &["top/b", "free", "own"]);
    // From the cache as well.
    let own = ["--sidecar=*", "--hold-marker=wait-*"];
    check(&own, &["top", "top/a/kit", "own", "own/kit"], &["top/b"]);
    write(&stage.dir.join("HOLD.md"), "x\n");
    check(&["--sidecar=*"], &["free", "free/kit", "top/b"], &[]);
    fs::remove_file(stage.dir.join("HOLD.md")).unwrap();
    let (out, _) = stage.json(&["--hold-marker=a/b"]);
    assert_eq!(out.status.code(), Some(2));

    // One that comes after the scan.
    let run = paused(&stage, "move", &[]);
    write(&stage.dir.join("hold.txt"), "x\n");
    let (out, all) = go_on(&stage, run);
    assert_eq!(out.status.code(), Some(1));
    all.assert_refused("free", "hold-marker");
    assert!(stage.dir.join("free/kit").is_dir());
}

#[test]
fn the_age_of_a_whole_entry_counts_when_asked() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("entry-age");
    for name in ["entry/kit", "other/kit"] {
        stage.clone(name);
    }
    let note = stage.dir.join("entry/BODY.md");
    write(&note, "x\n");
    let later = std::time::SystemTime::now() + Duration::from_secs(3600);
    let file = fs::File::options().write(true).open(&note).unwrap();
    file.set_modified(later).unwrap();
    drop(file);
    let all = stage.kits(&[]);
    assert_eq!(all.codes("entry"), ["young"]);
    all.assert_safe("entry/kit");
    let all = stage.kits(&["--whole-entry-age"]);
    assert_eq!(all.codes("entry/kit"), ["young"]);
    assert_eq!(all.kit("entry/kit")["cached"], true);
    all.assert_safe("other");

    // A change that comes after the scan counts, and the move of the first
    // kit does not.
    fs::remove_file(&note).unwrap();
    for name in ["entry/draft", "other/draft"] {
        write(&stage.dir.join(name), "x\n");
    }
    stage.clone("other/more");
    let run = paused(&stage, "move", &["--whole-entry-age"]);
    common::next_trash_second();
    write(&stage.dir.join("entry/draft"), "y\n");
    let (out, all) = go_on(&stage, run);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(all.codes("entry/kit"), ["young"]);
    for name in ["other/kit", "other/more"] {
        assert_eq!(all.kit(name)["action"], "trashed", "{name}");
    }
}

#[test]
fn the_map_names_the_remote_before_the_repository_does() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("map");
    let other = stage.bare("other");
    let kit = stage.clone("in/kit");
    let tip = commit(&kit, "c.txt", "c\n");
    git(&kit, &["push", "-q", other.to_str().unwrap(), "HEAD:main"]);
    git(&kit, &["update-ref", "-d", "refs/remotes/origin/HEAD"]);
    git(&kit, &["update-ref", "-d", "refs/remotes/origin/main"]);
    stage.kits(&[]).assert_refused("in", "unconfirmed");
    let map = stage.root.join("map.tsv");
    let hub = stage.hub.display();
    write(
        &map,
        &format!("# x\nin\t{hub}\nin/kit\t{}\n", other.display()),
    );
    let arg = format!("--remote-map={}", map.display());
    let all = stage.kits(&[&arg]);
    all.assert_safe("in");
    let remote = &all.kit("in")["remotes"][0];
    assert_eq!(remote["remote"], other.to_str().unwrap());
    assert_eq!(remote["targets"][0]["head"], tip.as_str());
    // More lines of one path are more remotes. A line for another path
    // leaves the verdict as it is.
    let far = format!("in/kit\t{hub}\nin/kit\t{}\n", other.display());
    write(&map, &far);
    let all = stage.kits(&[&arg]);
    all.assert_safe("in");
    assert_eq!(all.kit("in")["cached"], false);
    let used = all.kit("in")["remotes"].as_array().unwrap();
    assert_eq!(used.len(), 2, "{used:#?}");
    write(&map, &format!("{far}elsewhere\t{hub}\n"));
    assert_eq!(stage.kits(&[&arg]).kit("in")["cached"], true);
    write(&map, &format!("{far}in\t{hub}\n"));
    assert_eq!(stage.kits(&[&arg]).kit("in")["cached"], false);
    write(&map, "in kit\n");
    assert_eq!(stage.json(&[&arg]).0.status.code(), Some(1));
    fs::remove_file(&map).unwrap();
    assert_eq!(stage.json(&[&arg]).0.status.code(), Some(1));
}

#[test]
fn a_verdict_is_reused_only_while_all_it_rests_on_stays() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("cache");
    let kit = stage.clone("kit");
    let bad = stage.clone("bad");
    commit(&bad, "c.txt", "c\n");
    let cached = |args: &[&str]| {
        let all = stage.kits(args);
        all.assert_safe("kit");
        all.assert_refused("bad", "unconfirmed");
        ["kit", "bad"].map(|k| all.kit(k)["cached"].as_bool().unwrap())
    };
    assert_eq!(cached(&[]), [false, false]);
    let first = stage.kits(&[]);
    assert_eq!(first.evidence("kit", "HEAD"), ("exact", "main"));
    assert_eq!(cached(&[]), [true, true]);
    assert_eq!(cached(&["--no-cache"]), [false, false]);
    assert_eq!(cached(&[]), [true, true]);
    // Other options, then the first ones again.
    assert_eq!(cached(&["--sidecar=x"]), [false, false]);
    assert_eq!(cached(&[]), [false, false]);
    // One kit changed.
    git(&kit, &["update-ref", "refs/staged/x", "HEAD"]);
    assert_eq!(cached(&[]), [false, true]);
    assert_eq!(cached(&[]), [true, true]);
    // A target branch moved.
    commit(&stage.seed, "d.txt", "d\n");
    stage.publish("main");
    assert_eq!(cached(&[]), [false, false]);
    assert_eq!(cached(&[]), [true, true]);
    // The remote does not answer.
    fs::rename(&stage.hub, stage.root.join("gone")).unwrap();
    let all = stage.kits(&[]);
    all.assert_refused("kit", "remote-failed");
    assert_eq!(all.kit("kit")["cached"], false);
    fs::rename(stage.root.join("gone"), &stage.hub).unwrap();
    assert_eq!(cached(&[]), [false, false]);
}

/// Answer each connection on a local port with `answer`, or never. The
/// requests come back when the listener is asked for them.
fn serve(answer: Option<&'static str>) -> (String, std::sync::mpsc::Receiver<String>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/x.git", listener.local_addr().unwrap());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut open = Vec::new();
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut buf = [0; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            let _ = tx.send(String::from_utf8_lossy(&buf[..n]).into_owned());
            match answer {
                Some(text) => drop(stream.write_all(text.as_bytes())),
                None => open.push(stream),
            }
        }
    });
    (url, rx)
}

/// Whether any file below `dir` holds `text`.
fn holds_text(dir: &Path, text: &str) -> bool {
    common::state(&[dir]).into_iter().any(|(_, node)| {
        let common::Node::File(bytes) = node else {
            return false;
        };
        bytes.windows(text.len()).any(|w| w == text.as_bytes())
    })
}

#[test]
fn a_remote_that_fails_refuses_its_kits_and_leaks_no_credential() {
    if !common::have_git() {
        return;
    }
    let helper = Path::new(&git(Path::new("/"), &["--exec-path"])).join("git-remote-http");
    if !helper.exists() {
        common::skip("git has no http transport here; skipping");
        return;
    }
    let stage = Stage::new("auth");
    let denied = "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"x\"\r\n\
                  Content-Length: 0\r\nConnection: close\r\n\r\n";
    let (url, asked) = serve(Some(denied));
    let kit = stage.clone("kit");
    git(&kit, &["remote", "set-url", "origin", &url]);
    // The caller's own helper may be used, and the repository's may not.
    let (own, theirs) = (stage.root.join("own"), stage.root.join("theirs"));
    let helper = |mark: &Path| format!("!echo x >>'{}'; false", mark.display());
    write(
        &stage.home.join(".gitconfig"),
        &format!("[credential]\n\thelper = \"{}\"\n", helper(&own)),
    );
    git(&kit, &["config", "credential.helper", &helper(&theirs)]);
    git(
        &kit,
        &["config", "url.http://127.0.0.1:1/.insteadOf", "http://"],
    );
    let args = ["--json", "--older-than=0s", stage.dir.to_str().unwrap()];
    let mut c = stage.command(&args);
    c.env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "http.extraHeader")
        .env("GIT_CONFIG_VALUE_0", format!("X-Token: {SECRET}"));
    let (out, json) = report(&mut c);
    assert_eq!(out.status.code(), Some(0), "{}", common::stderr_text(&out));
    let reason = &json["kits"][0]["reasons"][0];
    assert_eq!(reason["code"], "remote-failed", "{json:#}");
    let request = asked.recv_timeout(Duration::from_secs(60)).unwrap();
    assert!(request.contains(SECRET), "{request}");
    assert!(own.exists());
    assert!(!theirs.exists());
    let said = [out.stdout, out.stderr].concat();
    assert!(!String::from_utf8_lossy(&said).contains(SECRET));
    assert!(!holds_text(&stage.home, SECRET));
}

#[test]
fn a_remote_that_never_answers_is_given_up() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("slow");
    let (url, _asked) = serve(None);
    let kit = stage.clone("kit");
    git(&kit, &["remote", "set-url", "origin", &url]);
    let args = ["--json", "--older-than=0s", stage.dir.to_str().unwrap()];
    let mut c = stage.command(&args);
    let (_, json) = report(c.env("RTRASH_TEST_KITS_LIMIT_MS", "3000"));
    assert_eq!(json["kits"][0]["verdict"], "refused");
    assert_eq!(
        json["kits"][0]["reasons"][0]["code"], "remote-failed",
        "{json:#}"
    );
}

#[test]
fn a_password_in_a_url_refuses_the_kit_and_is_never_shown() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("password");
    for (name, url) in [
        ("https", format!("https://me:{SECRET}@host.invalid/x.git")),
        ("ssh", format!("ssh://me:{SECRET}@host.invalid/x.git")),
        (
            "encoded",
            format!("https://me:{SECRET}%40host.invalid/x.git"),
        ),
        ("twice", format!("ssh://me%253A{SECRET}%2540host.invalid/x")),
    ] {
        let kit = stage.clone(name);
        git(&kit, &["remote", "set-url", "origin", &url]);
    }
    let map = stage.root.join("map");
    stage.clone("mapped");
    write(
        &map,
        &format!("mapped\thttps://me:{SECRET}@host.invalid/y\n"),
    );
    let arg = format!("--remote-map={}", map.display());
    let (out, json) = stage.json(&[&arg]);
    let all = Report {
        dir: stage.dir.clone(),
        json,
    };
    for name in ["https", "ssh", "encoded", "twice", "mapped"] {
        assert_eq!(all.codes(name), ["password-url"]);
        assert!(all.detail(name).contains("host.invalid"));
    }
    let text = stage.command(&["--older-than=0s", &arg, stage.dir.to_str().unwrap()]);
    let text = { text }.output().unwrap();
    let said = [out.stdout, out.stderr, text.stdout, text.stderr].concat();
    assert!(!String::from_utf8_lossy(&said).contains(SECRET));
    assert!(!holds_text(&stage.home, SECRET));
}

#[test]
fn a_user_part_behind_an_encoded_at_is_never_shown() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("encoded-user");
    let gone = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    let (url, _asked) = serve(Some(gone));
    let kit = stage.clone("kit");
    let url = url.replace("http://", &format!("http://{SECRET}%40"));
    git(&kit, &["remote", "set-url", "origin", &url]);
    let (out, json) = stage.json(&[]);
    let reason = &json["kits"][0]["reasons"][0];
    assert_eq!(reason["code"], "remote-failed", "{json:#}");
    let detail = reason["detail"].as_str().unwrap();
    assert!(detail.starts_with("http://127.0.0.1:"), "{detail}");
    let said = [out.stdout, out.stderr].concat();
    assert!(!String::from_utf8_lossy(&said).contains(SECRET));
    assert!(!holds_text(&stage.home, SECRET));
}

/// Times, sizes and modes below `dir`, which [`common::state`] leaves out.
fn stats(dir: &Path) -> Vec<(PathBuf, i64, i64, i64, i64, u32)> {
    use std::os::unix::fs::MetadataExt;
    let paths = common::state(&[dir]).into_iter().map(|(p, _)| p);
    paths
        .map(|p| {
            let m = fs::symlink_metadata(&p).unwrap();
            (
                p,
                m.mtime(),
                m.mtime_nsec(),
                m.ctime(),
                m.ctime_nsec(),
                m.mode(),
            )
        })
        .collect()
}

#[test]
fn an_inspected_repository_stays_as_it_was() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("unchanged");
    let kit = stage.clone("pair/kit");
    git(&kit, &["commit", "-q", "--amend", "-m", "Rewritten"]);
    git(&kit, &["worktree", "add", "-q", "--detach", "../tree"]);
    let bundle = stage.dir.join("pair/x.bundle");
    git(
        &kit,
        &["bundle", "create", "-q", bundle.to_str().unwrap(), "main"],
    );
    // An index whose times are stale, which git status would write again,
    // and programs that the config of the kit would start.
    let old = fs::File::options()
        .write(true)
        .open(kit.join("a.txt"))
        .unwrap();
    old.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_000_000_000))
        .unwrap();
    drop(old);
    let mark = stage.root.join("ran");
    let run = format!("touch '{}'; cat", mark.display());
    for key in [
        "core.fsmonitor",
        "filter.x.clean",
        "filter.x.smudge",
        "diff.external",
    ] {
        git(&kit, &["config", key, &run]);
    }
    write(&kit.join(".git/info/attributes"), "*.txt filter=x\n");
    let before = (common::state(&[&stage.dir]), stats(&stage.dir));
    let all = stage.kits(&["--remote", stage.hub.to_str().unwrap()]);
    all.assert_safe("pair");
    stage.kits(&["--no-cache"]);
    assert!(before == (common::state(&[&stage.dir]), stats(&stage.dir)));
    assert!(!mark.exists());
}

#[test]
fn the_agent_stores_are_never_opened() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("stores");
    for dir in [
        "/cursor/stores",
        "/cursor/stores/x",
        "/cursor/x/../stores/y/",
    ] {
        let out = stage.command(&["--json", dir]).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{dir}");
        assert!(common::stderr_text(&out).contains("agent stores"));
    }
    let store = stage.root.join("stores");
    let inside = store.join("repo");
    git(
        &stage.root,
        &[
            "clone",
            "-q",
            stage.hub.to_str().unwrap(),
            inside.to_str().unwrap(),
        ],
    );
    let way = stage.root.join("way");
    std::os::unix::fs::symlink(&store, &way).unwrap();
    let out = stage
        .command(&[way.join("repo").to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));

    let to = inside.join(".git");
    write(
        &stage.dir.join("file/.git"),
        &format!("gitdir: {}\n", to.display()),
    );
    write(&stage.dir.join("way/.git"), "gitdir: ../../way/repo/.git\n");
    let lent = stage.clone("alternates");
    let objects = format!("{}\n", to.join("objects").display());
    write(&lent.join(".git/objects/info/alternates"), &objects);
    let common_dir = stage.clone("common");
    write(
        &common_dir.join(".git/worktrees/x/commondir"),
        to.to_str().unwrap(),
    );
    let link = stage.clone("link");
    std::os::unix::fs::symlink(&inside, link.join("sub")).unwrap();
    let worktree = stage.clone("worktree");
    git(
        &worktree,
        &["config", "core.worktree", inside.to_str().unwrap()],
    );
    let ignore = stage.clone("ignore");
    git(
        &ignore,
        &[
            "config",
            "core.excludesFile",
            store.join("x").to_str().unwrap(),
        ],
    );
    // A stat or an open below a directory without x would be an error.
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&store, fs::Permissions::from_mode(0o000)).unwrap();
    let all = stage.kits(&[]);
    fs::set_permissions(&store, fs::Permissions::from_mode(0o755)).unwrap();
    for name in [
        "file",
        "way",
        "alternates",
        "common",
        "link",
        "worktree",
        "ignore",
    ] {
        all.assert_refused(name, "stores-link");
        assert!(!all.codes(name).contains(&"unreadable"), "{name}");
    }
}

#[test]
fn what_cannot_be_read_refuses_the_kit() {
    use std::os::unix::fs::PermissionsExt;
    if !common::have_git() {
        return;
    }
    // SAFETY: geteuid(2) reads no memory and cannot fail.
    if unsafe { libc::geteuid() } == 0 {
        common::skip("root reads every directory; skipping");
        return;
    }
    let stage = Stage::new("closed");
    let shut = |path: &Path, mode| {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    };
    let kit = stage.clone("kit");
    fs::create_dir(kit.join("closed")).unwrap();
    fs::create_dir(stage.dir.join("plain")).unwrap();
    shut(&kit.join("closed"), 0);
    shut(&stage.dir.join("plain"), 0);
    let all = stage.kits(&[]);
    shut(&kit.join("closed"), 0o755);
    shut(&stage.dir.join("plain"), 0o755);
    all.assert_refused("kit", "unreadable");
    all.assert_refused("plain", "unreadable");
    stage.kits(&[]).assert_safe("kit");
}

/// Wait until `path` is there, which a paused run makes.
fn wait_for(path: &Path, run: &mut Child) {
    for _ in 0..6000 {
        if path.exists() {
            return;
        }
        assert!(run.try_wait().unwrap().is_none(), "the run ended early");
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = run.kill();
    panic!("the run never came to its pause");
}

/// A `--trash` run that stops at `place` until the file it made is gone.
fn paused(stage: &Stage, place: &str, args: &[&str]) -> (Child, PathBuf) {
    let mark = stage.root.join(format!("pause-{place}"));
    let mut all = vec!["--json", "--older-than=0s", "--trash"];
    all.extend(args);
    all.push(stage.dir.to_str().unwrap());
    let mut run = stage
        .command(&all)
        .env(
            "RTRASH_TEST_KITS_PAUSE",
            format!("{place}={}", mark.display()),
        )
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_for(&mark, &mut run);
    (run, mark)
}

fn go_on(stage: &Stage, (run, mark): (Child, PathBuf)) -> (Output, Report) {
    fs::remove_file(mark).unwrap();
    let out = run.wait_with_output().unwrap();
    let json = serde_json::from_slice(&out.stdout).unwrap();
    let dir = stage.dir.clone();
    (out, Report { dir, json })
}

/// Whether each of `names` had a verdict from an earlier run.
fn cached(all: &Report, names: &[&str]) -> Vec<bool> {
    let cached = |name: &&str| all.find(name).is_some_and(|k| k["cached"] == true);
    names.iter().map(cached).collect()
}

/// A run in one thread that stops each time it has saved a verdict.
fn saving(stage: &Stage, args: &[&str]) -> (Child, PathBuf) {
    let mark = stage.root.join("pause-saved");
    let mut all = vec!["--json", "--older-than=0s"];
    all.extend(args);
    all.push(stage.dir.to_str().unwrap());
    let mut run = stage
        .command(&all)
        .env("RAYON_NUM_THREADS", "1")
        .env(
            "RTRASH_TEST_KITS_PAUSE",
            format!("saved={}", mark.display()),
        )
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_for(&mark, &mut run);
    (run, mark)
}

#[test]
fn a_run_that_is_killed_or_stopped_keeps_its_verdicts() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("killed");
    let names = ["a", "b", "c"];
    for name in names {
        stage.clone(name);
    }
    let (mut run, mark) = saving(&stage, &[]);
    run.kill().unwrap();
    run.wait().unwrap();
    fs::remove_file(&mark).unwrap();
    // The next run starts with the entries that have no verdict.
    let (run, mark) = saving(&stage, &[]);
    let pid = run.id().to_string();
    assert!(Command::new("kill")
        .args(["-INT", &pid])
        .status()
        .unwrap()
        .success());
    // The run takes the signal while it waits for the file to go.
    std::thread::sleep(Duration::from_millis(200));
    fs::remove_file(&mark).unwrap();
    let out = run.wait_with_output().unwrap();
    assert_eq!(
        out.status.code(),
        Some(130),
        "{}",
        common::stderr_text(&out)
    );
    let all = stage.kits(&[]);
    assert_eq!(cached(&all, &names), [true, true, false]);
    assert_eq!(cached(&stage.kits(&[]), &names), [true; 3]);
}

#[test]
fn a_run_past_its_time_budget_moves_nothing_and_the_next_goes_on() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("budget");
    let names = ["a", "b", "c"];
    for name in names {
        stage.clone(name);
    }
    let run = saving(&stage, &["--time-budget=10s", "--trash"]);
    let budget = Instant::now() + Duration::from_secs(10);
    while Instant::now() <= budget {
        std::thread::sleep(Duration::from_millis(20));
    }
    let (out, all) = go_on(&stage, run);
    let err = common::stderr_text(&out);
    assert_eq!(out.status.code(), Some(3), "{err}");
    assert!(err.contains("2 entries not reached"), "{err}");
    assert_eq!(all.json["totals"]["not_reached"], 2);
    assert_eq!(all.json["totals"]["kits"], 1);
    assert_eq!(all.json["totals"]["other_entries"], 0);
    all.assert_safe("a");
    assert!(names.iter().all(|name| stage.dir.join(name).is_dir()));
    let all = stage.kits(&["--time-budget=10m"]);
    assert_eq!(cached(&all, &names), [true, false, false]);
    assert_eq!(all.json["totals"]["not_reached"], 0);
    // A run that reaches nothing drops no verdict.
    let (out, json) = stage.json(&["--time-budget=0s"]);
    assert_eq!(out.status.code(), Some(3));
    assert_eq!(json["totals"]["not_reached"], 3);
    assert_eq!(cached(&stage.kits(&[]), &names), [true; 3]);
    for bad in ["30", "x", "5q"] {
        let (out, _) = stage.json(&[&format!("--time-budget={bad}")]);
        assert_eq!(out.status.code(), Some(2), "{bad}");
    }
}

/// The first entry needs more than any run has. The others are judged all
/// the same, and then the runs refuse that one and end.
#[test]
fn a_kit_larger_than_the_time_budget_holds_up_no_other() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("budget-large");
    let large = stage.dir.join("a-large");
    fs::create_dir(&large).unwrap();
    let to = large.join("kit.bundle");
    let to = to.to_str().unwrap();
    git(&stage.seed, &["bundle", "create", "-q", to, "main"]);
    write(&large.join("note.txt"), "in no commit\n");
    stage.clone("b");
    stage.clone("c");
    let hub = format!("--remote={}", stage.hub.display());
    let slow = "case \"$*\" in *hash-object*) sleep 20 ;; esac";
    let dir = stage.dir.clone();
    let mut cuts = 0;
    let all = loop {
        let args = ["--trash", "--time-budget=6s", &hub];
        let mut run = with_git(&stage, slow, &args);
        let (out, json) = report(run.env("RAYON_NUM_THREADS", "1"));
        let dir = dir.clone();
        let all = Report { dir, json };
        if out.status.success() {
            break all;
        }
        assert_eq!(out.status.code(), Some(3), "{}", common::stderr_text(&out));
        assert!(all.find("a-large").is_none(), "{:#}", all.json);
        for name in ["a-large", "b", "c"] {
            assert!(stage.dir.join(name).is_dir(), "{name}");
        }
        cuts += 1;
        assert!(cuts < 10, "{:#}", all.json);
    };
    assert!(cuts >= 2, "one cut is not enough to give up");
    assert_eq!(all.codes("a-large"), ["time-budget"]);
    assert_eq!(all.kit("a-large")["cached"], false);
    assert!(large.is_dir());
    for name in ["b", "c"] {
        assert_eq!(all.kit(name)["action"], "trashed", "{name}");
    }
    // Neither a cut nor that refusal is a verdict.
    let all = stage.kits(&["--time-budget=10m", &hub]);
    assert_eq!(all.codes("a-large"), ["other-file"]);
    assert_eq!(all.kit("a-large")["cached"], false);
    let all = stage.kits(&["--time-budget=6s", &hub]);
    assert_eq!(all.codes("a-large"), ["other-file"]);
    assert_eq!(all.kit("a-large")["cached"], true);
}

/// The seam says that DIR is on a file system such as FAT, where an edit can
/// leave every time as it was.
#[test]
fn a_kit_on_a_file_system_without_change_times_is_refused() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("no-change-time");
    let kit = stage.clone("kit");
    let blind = |more: &[&str]| {
        let mut args = vec!["--json", "--older-than=0s"];
        args.extend(more);
        args.push(stage.dir.to_str().unwrap());
        let mut c = stage.command(&args);
        let (out, json) = report(c.env("RTRASH_TEST_KITS_CHANGE_TIME", "0"));
        assert!(out.status.success(), "{}", common::stderr_text(&out));
        let dir = stage.dir.clone();
        Report { dir, json }
    };
    for args in [&[][..], &[], &["--trash"]] {
        let all = blind(args);
        assert_eq!(all.codes("kit"), ["no-change-time"]);
        assert_eq!(cached(&all, &["kit"]), [false]);
    }
    assert!(kit.exists());
    let all = stage.kits(&[]);
    all.assert_safe("kit");
    assert_eq!(cached(&all, &["kit"]), [false]);
    let all = blind(&[]);
    assert_eq!(all.codes("kit"), ["no-change-time"]);
    assert_eq!(cached(&all, &["kit"]), [false]);
}

/// Its files are not the same in any 2 runs, so each cut is its first.
#[test]
fn a_large_kit_that_keeps_changing_holds_up_no_other() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("budget-change");
    let large = stage.dir.join("a-large");
    fs::create_dir(&large).unwrap();
    let to = large.join("kit.bundle");
    let to = to.to_str().unwrap();
    git(&stage.seed, &["bundle", "create", "-q", to, "main"]);
    stage.clone("b");
    let hub = format!("--remote={}", stage.hub.display());
    let slow = "case \"$*\" in *hash-object*) sleep 20 ;; esac";
    let mut cuts = 0;
    let all = loop {
        write(&large.join("note.txt"), &format!("in no commit {cuts}\n"));
        let args = ["--older-than=1h", "--time-budget=6s", &hub];
        let mut run = with_git(&stage, slow, &args);
        let (out, json) = report(run.env("RAYON_NUM_THREADS", "1"));
        let dir = stage.dir.clone();
        if out.status.success() {
            break Report { dir, json };
        }
        assert_eq!(out.status.code(), Some(3), "{}", common::stderr_text(&out));
        cuts += 1;
        assert!(cuts < 10, "{json:#}");
    };
    assert_eq!(all.codes("a-large"), ["time-budget", "young"]);
    assert_eq!(all.codes("b"), ["young"]);
}

#[test]
fn a_second_run_on_the_same_dir_ends_at_once() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("overlap");
    let kit = stage.clone("kit");
    let mut first = paused(&stage, "move", &[]);
    let (out, json) = stage.json(&["--trash"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(json, Value::Null);
    assert!(common::stderr_text(&out).contains("another run"));
    assert!(kit.is_dir());
    // The lock goes with the process that has it.
    first.0.kill().unwrap();
    first.0.wait().unwrap();
    stage.kits(&["--trash"]).assert_safe("kit");
    assert!(!kit.exists());
}

#[test]
fn trash_moves_the_safe_kits_and_no_other_entry() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("trash");
    let old = stage.root.join("kit");
    write(&old, "old\n");
    let put = common::rtrash(&stage.home)
        .args(["put", old.to_str().unwrap()])
        .status();
    assert!(put.unwrap().success());
    let kit = stage.clone("kit");
    let bad = stage.clone("bad");
    commit(&bad, "c.txt", "c\n");
    let args = [
        "--json",
        "--older-than=0s",
        "--trash",
        stage.dir.to_str().unwrap(),
    ];
    let mut c = stage.command(&args);
    // A retention budget is for put to keep, not for this run.
    let (out, json) = report(c.env("RTRASH_MAX_SIZE", "1"));
    assert!(out.status.success(), "{}", common::stderr_text(&out));
    let all = Report {
        dir: stage.dir.clone(),
        json,
    };
    let entry = all.kit("kit")["entry"].as_str().unwrap().to_string();
    assert_eq!(all.kit("kit")["action"], "trashed");
    assert_eq!(all.kit("bad")["action"], "none");
    assert!(!kit.exists() && bad.is_dir());
    assert_eq!(stage.trash_names().len(), 2);
    assert!(stage.trash_names().contains(&entry));
    let undo = common::rtrash(&stage.home).arg("undo").output().unwrap();
    assert!(undo.status.success(), "{}", common::stderr_text(&undo));
    assert!(kit.is_dir());
}

#[test]
fn purge_deletes_only_the_entries_of_this_run() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("purge");
    let old = stage.root.join("kit");
    write(&old, "old\n");
    let put = common::rtrash(&stage.home)
        .args(["put", old.to_str().unwrap()])
        .status();
    assert!(put.unwrap().success());
    for name in ["kit", "two/kit"] {
        stage.clone(name);
    }
    let all = stage.kits(&["--trash", "--purge"]);
    for name in ["kit", "two"] {
        assert_eq!(all.kit(name)["action"], "purged");
        assert!(all.kit(name)["entry"].is_string());
        assert!(!stage.dir.join(name).exists());
    }
    assert_eq!(stage.trash_names(), ["kit"]);
    let trash = stage.home.join("xdg/Trash");
    assert_eq!(fs::read(trash.join("files/kit")).unwrap(), b"old\n");
    let records = fs::read_dir(trash.join("info")).unwrap().count();
    assert_eq!(records, 1);
}

#[test]
fn the_guards_on_permanent_deletion_hold_for_purge() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("guards");
    let kits = [stage.clone("one"), stage.clone("two")];
    let dir = stage.dir.to_str().unwrap();
    let args = ["--json", "--older-than=0s", "--trash", "--purge", dir];
    let outside = stage.root.join("elsewhere");
    fs::create_dir(&outside).unwrap();
    for (key, value) in [
        ("RTRASH_NO_PERMANENT", "1"),
        ("RTRASH_MAX_PERMANENT", "1"),
        ("RTRASH_ALLOW_ROOTS", outside.to_str().unwrap()),
    ] {
        let out = stage.command(&args).env(key, value).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{key}");
        assert!(kits.iter().all(|k| k.is_dir()), "{key}");
    }
    let out = stage
        .command(&args)
        .env("RTRASH_MACOS_TRASH", "finder")
        .output();
    assert_eq!(out.unwrap().status.code(), Some(2));
    assert!(kits.iter().all(|k| k.is_dir()));
}

#[test]
fn a_kit_that_changed_after_its_verdict_stays() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("changed");
    let kit = stage.clone("kit");
    let run = paused(&stage, "move", &[]);
    write(&kit.join("late.txt"), "late\n");
    let (out, all) = go_on(&stage, run);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(all.kit("kit")["action"], "failed");
    assert_eq!(all.codes("kit"), ["changed"]);
    assert!(kit.is_dir());
    fs::remove_file(kit.join("late.txt")).unwrap();

    let run = paused(&stage, "move", &[]);
    git(&stage.seed, &["reset", "-q", "--hard", "HEAD~1"]);
    stage.publish("main");
    let (out, all) = go_on(&stage, run);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(all.codes("kit"), ["changed"]);
    assert!(kit.is_dir());
}

/// The ctime alone tells of an edit of the same length whose mtime was put
/// back. The purge of an earlier kit must not make the run ignore it.
#[test]
fn an_edit_after_an_earlier_purge_keeps_the_kit() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("edit-after-purge");
    stage.clone("a");
    let kit = stage.clone("b");
    let run = paused(&stage, "purge", &["--purge"]);
    let path = kit.join("a.txt");
    let mtime = fs::metadata(&path).unwrap().modified().unwrap();
    let mut file = fs::File::options().write(true).open(&path).unwrap();
    file.write_all(b"ONE\n").unwrap();
    file.set_modified(mtime).unwrap();
    drop(file);
    let (out, all) = go_on(&stage, run);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(all.kit("a")["action"], "purged");
    assert_eq!(all.codes("b"), ["changed"]);
    assert_eq!(fs::read(&path).unwrap(), b"ONE\n");
}

#[test]
fn a_trash_entry_that_changed_is_not_purged() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("swapped");
    stage.clone("kit");
    let run = paused(&stage, "purge", &["--purge"]);
    let payload = stage.home.join("xdg/Trash/files/kit");
    write(&payload.join("late.txt"), "late\n");
    let (out, all) = go_on(&stage, run);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(all.kit("kit")["action"], "failed");
    assert_eq!(all.kit("kit")["entry"], "kit");
    assert!(payload.join("late.txt").exists());
}

#[test]
fn ctrl_c_stops_after_the_kit_in_hand() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("stop");
    let kits = [stage.clone("one"), stage.clone("two")];
    let args = [
        "--json",
        "--older-than=0s",
        "--trash",
        stage.dir.to_str().unwrap(),
    ];
    let mut c = stage.command(&args);
    let (out, json) = report(c.env("RTRASH_TEST_SIGINT", "after-item:1"));
    assert_eq!(out.status.code(), Some(130));
    assert_eq!(json["totals"]["trashed"], 1);
    assert_eq!(kits.iter().filter(|k| k.is_dir()).count(), 1);
}

#[test]
fn trash_dir_and_home_only_pick_the_trash() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("pick");
    stage.clone("one");
    let pin = stage.root.join("pin");
    stage.kits(&["--trash", "--trash-dir", pin.to_str().unwrap()]);
    assert!(pin.join("files/one/.git").is_dir());
    stage.clone("two");
    stage.kits(&["--trash", "--home-only"]);
    assert_eq!(stage.trash_names(), ["two"]);
}

#[test]
fn a_linked_dir_and_links_in_it() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("links");
    stage.clone("kit");
    let away = stage.root.join("away");
    git(
        &stage.root,
        &[
            "clone",
            "-q",
            stage.hub.to_str().unwrap(),
            away.to_str().unwrap(),
        ],
    );
    std::os::unix::fs::symlink(&away, stage.dir.join("link")).unwrap();
    let way = stage.root.join("way");
    std::os::unix::fs::symlink(&stage.dir, &way).unwrap();
    let args = [
        "--json",
        "--older-than=0s",
        "--trash",
        way.to_str().unwrap(),
    ];
    let (out, json) = report(&mut stage.command(&args));
    assert!(out.status.success(), "{}", common::stderr_text(&out));
    assert_eq!(json["totals"]["kits"], 1);
    assert_eq!(json["totals"]["trashed"], 1);
    assert!(away.is_dir() && stage.dir.join("link").is_symlink());
}

#[test]
fn a_sha256_repository_is_checked_too() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("sha256");
    let hub = stage.root.join("remotes/wide.git");
    let kit = stage.dir.join("kit");
    for (dir, bare) in [(&hub, true), (&kit, false)] {
        fs::create_dir_all(dir).unwrap();
        let mut args = vec!["init", "-q", "-b", "main", "--object-format=sha256"];
        args.extend(bare.then_some("--bare"));
        git(dir, &args);
    }
    commit(&kit, "a.txt", "one\n");
    git(&kit, &["remote", "add", "origin", hub.to_str().unwrap()]);
    git(&kit, &["push", "-q", "origin", "main"]);
    git(&kit, &["commit", "-q", "--amend", "-m", "Rewritten"]);
    let bundle = stage.dir.join("wide.bundle");
    git(
        &kit,
        &["bundle", "create", "-q", bundle.to_str().unwrap(), "main"],
    );
    git(&kit, &["update-ref", "-d", "refs/remotes/origin/main"]);
    let all = stage.kits(&["--remote", hub.to_str().unwrap()]);
    all.assert_safe("kit");
    all.assert_safe("wide.bundle");
    assert_eq!(
        all.evidence("wide.bundle", "refs/heads/main"),
        ("tree", "main")
    );
}

#[test]
fn the_text_report_names_each_kit_and_the_totals() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("text");
    stage.clone("good");
    let bad = stage.clone("bad");
    write(&bad.join("x.txt"), "x\n");
    let dir = stage.dir.to_str().unwrap();
    let out = stage.command(&["--older-than=0s", dir]).output().unwrap();
    assert!(out.status.success());
    let text = String::from_utf8(out.stdout).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 3, "{text}");
    assert!(lines[0].starts_with("refused ") && lines[0].contains("untracked (x.txt"));
    assert!(lines[1].starts_with("safe ") && lines[1].ends_with("/good"));
    assert!(lines[2].starts_with("2 kits: 1 safe ("), "{text}");
}

#[test]
fn bad_command_lines_and_directories() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("usage");
    let repo = stage.clone("kit");
    let dir = stage.dir.to_str().unwrap();
    let inside = format!("--state-dir={dir}/state");
    for (args, code) in [
        (vec![], 2),
        (vec![dir, dir], 2),
        (vec!["--purge", dir], 2),
        (vec!["-n", "--trash", dir], 2),
        (vec!["--depth=0", dir], 2),
        (vec!["--older-than=x", dir], 2),
        (vec!["--remote=", dir], 2),
        (vec!["--nope", dir], 2),
        (vec![&inside, dir], 2),
        (vec![repo.to_str().unwrap()], 2),
        (vec!["/nonexistent"], 1),
        (vec!["--help"], 0),
    ] {
        let out = stage.command(&args).output().unwrap();
        assert_eq!(
            out.status.code(),
            Some(code),
            "{args:?}: {}",
            common::stderr_text(&out)
        );
    }
    let help = stage.command(&["--help"]).output().unwrap();
    let text = String::from_utf8(help.stdout).unwrap();
    assert!(text.contains("whose check used most of the time"), "{text}");
    assert!(
        text.contains("in 2 runs and did not end is refused with"),
        "{text}"
    );
    assert!(
        text.contains("time-budget, until the kit changes"),
        "{text}"
    );
    let state = stage.home.join("open");
    fs::create_dir(&state).unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&state, fs::Permissions::from_mode(0o777)).unwrap();
    let arg = format!("--state-dir={}", state.display());
    assert_eq!(stage.json(&[&arg]).0.status.code(), Some(1));
}

/// Add a linked work tree of `repo` beside it, at the live tip.
fn link_tree(repo: &Path, name: &str) -> PathBuf {
    let to = repo.parent().unwrap().join(name);
    let to_text = to.to_str().unwrap();
    git(
        repo,
        &["worktree", "add", "-q", "--detach", to_text, "main"],
    );
    to
}

/// A commit on no branch and on no remote, that `work` does not have checked
/// out.
fn lone_commit(work: &Path) -> String {
    let tree = git(work, &["hash-object", "-w", "-t", "tree", "/dev/null"]);
    git(work, &["commit-tree", "-m", "Only here", &tree])
}

/// Kits below `kind` in which a ref of a linked work tree has the name of
/// another ref: with a commit that only that ref names, and with a live one.
fn share_ref_names(stage: &Stage, kind: &str, clone: &dyn Fn(&str) -> PathBuf) {
    for (n, of) in ["worktree", "bisect", "rewritten"].iter().enumerate() {
        let name = format!("refs/{of}/x");
        let repo = clone(&format!("{kind}-{n}/repo"));
        let tree = link_tree(&repo, "tree");
        git(&repo, &["update-ref", &name, "main"]);
        git(&tree, &["update-ref", &name, &lone_commit(&tree)]);
        git(&repo, &["pack-refs", "--all"]);
    }
    let repo = clone(&format!("{kind}-two/repo"));
    let (one, two) = (link_tree(&repo, "one"), link_tree(&repo, "two"));
    git(&one, &["update-ref", "refs/worktree/x", "main"]);
    git(&two, &["update-ref", "refs/worktree/x", &lone_commit(&two)]);
    let repo = clone(&format!("{kind}-only/repo"));
    let tree = link_tree(&repo, "tree");
    git(
        &tree,
        &["update-ref", "refs/worktree/x", &lone_commit(&tree)],
    );
    let repo = clone(&format!("{kind}-live/repo"));
    let (one, two) = (link_tree(&repo, "one"), link_tree(&repo, "two"));
    git(&repo, &["update-ref", "refs/worktree/x", "main"]);
    git(&one, &["update-ref", "refs/worktree/x", "main"]);
    git(&two, &["update-ref", "refs/worktree/x", "main~1"]);

    let all = stage.kits(&[]);
    for (kit, name) in [
        ("0", "worktrees/tree/refs/worktree/x"),
        ("1", "worktrees/tree/refs/bisect/x"),
        ("2", "worktrees/tree/refs/rewritten/x"),
        ("two", "worktrees/two/refs/worktree/x"),
        ("only", "refs/worktree/x"),
    ] {
        let kit = format!("{kind}-{kit}");
        assert_eq!(all.codes(&kit), ["unconfirmed"], "{kit}");
        assert!(all.detail(&kit).contains(name), "{}", all.detail(&kit));
    }
    let live = format!("{kind}-live");
    all.assert_safe(&live);
    let own = "worktrees/two/refs/worktree/x";
    assert_eq!(all.evidence(&live, own), ("exact", "main"));
}

#[test]
fn a_linked_worktree_ref_with_a_shared_name_is_checked() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("worktree-refs");
    share_ref_names(&stage, "files", &|name| stage.clone(name));
}

#[test]
fn a_linked_worktree_ref_in_a_reftable_is_checked() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("worktree-reftable");
    if stage.reftable_clone("plain").is_none() {
        common::skip("git has no reftable here; skipping");
        return;
    }
    let clone = |name: &str| stage.reftable_clone(name).unwrap();
    share_ref_names(&stage, "reftable", &clone);
    // Git reads the reftable without the `refs/heads` file that it writes.
    let refs = "reftable-only/repo/.git/worktrees/tree/refs";
    fs::remove_dir_all(stage.dir.join(refs)).unwrap();
    let all = stage.kits(&[]);
    assert_eq!(all.codes("reftable-only"), ["unconfirmed"]);
}

/// Git reads a ref that a linked work tree has for itself from the
/// `packed-refs` of the repository when the work tree has no file for it.
#[test]
fn a_linked_worktree_ref_in_packed_refs_is_checked() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("worktree-packed-refs");
    let of_seed = |name| git(&stage.seed, &["rev-parse", name]);
    let (main, earlier) = (of_seed("main"), of_seed("main~1"));
    // The repository has a file for the ref, and packed-refs has `oid`.
    let pack = |repo: &Path, name: &str, oid: &str, before: &str| {
        git(repo, &["update-ref", name, "main"]);
        let text = format!("# pack-refs with: peeled fully-peeled \n{before}{oid} {name}\n");
        write(&repo.join(".git/packed-refs"), &text);
    };
    for of in ["worktree", "bisect", "rewritten"] {
        let name = format!("refs/{of}/x");
        for kit in [format!("{of}-lone"), format!("{of}-live")] {
            let repo = stage.clone(&format!("{kit}/repo"));
            let tree = link_tree(&repo, "tree");
            let lone = lone_commit(&tree);
            let is_lone = kit.ends_with("lone");
            pack(&repo, &name, if is_lone { &lone } else { &earlier }, "");
        }
    }
    // The name comes after 4 MiB of other refs.
    let repo = stage.clone("long/repo");
    let lone = lone_commit(&link_tree(&repo, "tree"));
    let long = "a".repeat(4000);
    let before: String = (0..1100)
        .map(|n| format!("{main} refs/tags/{long}{n:04}\n"))
        .collect();
    assert!(before.len() > 4 << 20);
    pack(&repo, "refs/worktree/x", &lone, &before);
    let repo = stage.clone("plain/repo");
    link_tree(&repo, "tree");
    git(&repo, &["pack-refs", "--all"]);

    // A mirror of a local repository has its own refs in packed-refs.
    let from = stage.root.join("from");
    let (hub, from_text) = (stage.hub.to_str().unwrap(), from.to_str().unwrap());
    git(&stage.root, &["clone", "-q", hub, from_text]);
    git(
        &from,
        &["update-ref", "refs/worktree/x", &lone_commit(&from)],
    );
    let mirror = stage.dir.join("mirror/repo.git");
    fs::create_dir_all(mirror.parent().unwrap()).unwrap();
    let mirror_text = mirror.to_str().unwrap();
    git(
        &stage.root,
        &["clone", "-q", "--mirror", from_text, mirror_text],
    );
    let packed = fs::read_to_string(mirror.join("packed-refs")).unwrap();
    assert!(packed.contains(" refs/worktree/x\n"), "{packed}");
    git(&mirror, &["remote", "set-url", "origin", hub]);
    git(&mirror, &["update-ref", "refs/worktree/x", "main"]);
    link_tree(&mirror, "tree");

    let all = stage.kits(&[]);
    for (kit, name) in [
        ("worktree-lone", "worktrees/tree/refs/worktree/x"),
        ("bisect-lone", "worktrees/tree/refs/bisect/x"),
        ("rewritten-lone", "worktrees/tree/refs/rewritten/x"),
        ("long", "worktrees/tree/refs/worktree/x"),
        ("mirror", "worktrees/tree/refs/worktree/x"),
    ] {
        assert_eq!(all.codes(kit), ["unconfirmed"], "{kit}");
        assert!(all.detail(kit).contains(name), "{}", all.detail(kit));
    }
    for of in ["worktree", "bisect", "rewritten"] {
        let (kit, name) = (format!("{of}-live"), format!("worktrees/tree/refs/{of}/x"));
        all.assert_safe(&kit);
        assert_eq!(all.evidence(&kit, &name), ("exact", "main"));
    }
    all.assert_safe("plain");
}

/// Copy the files of the work tree `from`, with `git_file` as its `.git`.
fn copy_tree(from: &Path, to: &Path, git_file: &str) {
    for name in ["a.txt", "b.txt"] {
        write(
            &to.join(name),
            &fs::read_to_string(from.join(name)).unwrap(),
        );
    }
    write(&to.join(".git"), &format!("gitdir: {git_file}\n"));
}

#[test]
fn two_git_files_for_one_gitdir_refuse_the_kit() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("duplicate-gitdir");
    let dir = |name: &str| stage.dir.join(name);
    let unsaved = |name: &str| write(&dir(name).join("unsaved.txt"), "only here\n");

    link_tree(&stage.clone("linked/repo"), "tree");
    let to = "../repo/.git/worktrees/tree";
    copy_tree(&dir("linked/tree"), &dir("linked/a-copy"), to);
    unsaved("linked/a-copy");

    let (hub, bare) = (stage.hub.to_str().unwrap(), dir("bare/repo.git"));
    let bare_text = bare.to_str().unwrap();
    git(&stage.root, &["clone", "-q", "--bare", hub, bare_text]);
    git(&bare, &["read-tree", "main"]);
    for name in ["bare/a", "bare/b"] {
        copy_tree(&stage.seed, &dir(name), "../repo.git");
    }
    unsaved("bare/a");

    // One path is relative and the other is absolute.
    let repo = stage.clone("main/repo");
    copy_tree(&repo, &dir("main/a"), "../repo/.git");
    let git_dir = repo.join(".git");
    copy_tree(&repo, &dir("main/b"), git_dir.to_str().unwrap());
    unsaved("main/a");

    // One of them alone is checked as one more work tree.
    for name in ["one", "one-more"] {
        let repo = stage.clone(&format!("{name}/repo"));
        copy_tree(&repo, &dir(name).join("a"), "../repo/.git");
    }
    unsaved("one-more/a");
    link_tree(&stage.clone("plain/repo"), "tree");
    stage.clone("clone");

    let all = stage.kits(&[]);
    for (name, one, two) in [
        ("linked", "a-copy", "tree"),
        ("bare", "a", "b"),
        ("main", "a", "b"),
    ] {
        all.assert_refused(name, "broken-repository");
        let what = format!("{one} and {two} name the same git directory");
        assert!(all.detail(name).contains(&what), "{}", all.detail(name));
    }
    for name in ["one", "plain", "clone"] {
        all.assert_safe(name);
    }
    assert_eq!(all.codes("one-more"), ["untracked"]);
}

/// Give the hub a submodule `sub`, which has a submodule `inner`.
fn publish_submodules(stage: &Stage) {
    let add = |to: &Path, name: &str, work: &str| {
        let hub = stage.bare(name);
        let seed = stage.root.join(format!("seed-{name}"));
        fs::create_dir_all(&seed).unwrap();
        git(&seed, &["init", "-q", "-b", "main"]);
        commit(&seed, "s.txt", &format!("{name}\n"));
        let hub = hub.to_str().unwrap().to_string();
        git(&seed, &["push", "-q", &hub, "HEAD:refs/heads/main"]);
        let allow = "protocol.file.allow=always";
        git(to, &["-c", allow, "submodule", "add", "-q", &hub, work]);
        git(to, &["commit", "-q", "-m", &format!("Add {name}")]);
        (seed, hub)
    };
    let (sub, hub) = add(&stage.seed, "sub", "sub");
    add(&sub, "inner", "inner");
    git(&sub, &["push", "-q", &hub, "HEAD:refs/heads/main"]);
    let work = stage.seed.join("sub");
    git(&work, &["pull", "-q", &hub, "main"]);
    git(&stage.seed, &["commit", "-q", "-a", "-m", "Move sub"]);
    stage.publish("main");
}

/// Initialize the submodule `sub` of `work`, but not the one inside it.
fn init_sub(work: &Path) -> PathBuf {
    let allow = "protocol.file.allow=always";
    git(work, &["-c", allow, "submodule", "update", "-q", "--init"]);
    work.join("sub")
}

#[test]
fn a_file_in_an_uninitialized_submodule_refuses_the_kit() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("uninit-submodule");
    publish_submodules(&stage);
    let sub = |kit: &str| stage.clone(kit).join("sub");

    assert!(sub("empty").is_dir());
    fs::create_dir_all(sub("empty-dirs").join("a/b")).unwrap();
    init_sub(&stage.clone("init"));
    write(&init_sub(&stage.clone("init-new")).join("new.txt"), "x\n");

    write(&sub("file").join("new.txt"), "x\n");
    write(&sub("deep").join("a/b/new.txt"), "x\n");
    std::os::unix::fs::symlink("gone", sub("link").join("to")).unwrap();
    sub("repo");
    stage.clone("repo/sub/nested");
    let inner = init_sub(&stage.clone("inner")).join("inner");
    write(&inner.join("new.txt"), "x\n");
    link_tree(&stage.clone("tree/repo"), "work");
    write(&stage.dir.join("tree/work/sub/new.txt"), "x\n");
    link_tree(&stage.clone("tree-empty/repo"), "work");

    // What only looks like a repository is no submodule either.
    let odd = sub("git-dir");
    fs::create_dir(odd.join(".git")).unwrap();
    write(&odd.join("new.txt"), "x\n");
    let odd = sub("git-file");
    write(&odd.join(".git"), "");
    write(&odd.join("new.txt"), "x\n");
    let odd = sub("git-gone");
    write(&odd.join(".git"), "gitdir: ../.git/modules/sub\n");
    write(&odd.join("new.txt"), "x\n");
    let odd = sub("bare-like");
    for name in ["objects", "refs"] {
        fs::create_dir(odd.join(name)).unwrap();
    }
    write(&odd.join("HEAD"), "x\n");
    write(&odd.join("new.txt"), "x\n");

    let all = stage.kits(&[]);
    for name in ["empty", "empty-dirs", "init", "tree-empty"] {
        all.assert_safe(name);
    }
    for (name, place) in [
        ("file", "sub/new.txt in ."),
        ("deep", "sub/a/b/new.txt in ."),
        ("link", "sub/to in ."),
        ("repo", "sub/nested/"),
        ("inner", "inner/new.txt in sub"),
        ("tree", "sub/new.txt in work"),
        ("init-new", "new.txt in sub"),
    ] {
        assert_eq!(all.codes(name), ["untracked"], "{name}");
        assert!(all.detail(name).contains(place), "{}", all.detail(name));
    }
    for (name, code) in [
        ("git-dir", "broken-repository"),
        ("git-file", "broken-repository"),
        ("git-gone", "outside-repository"),
        ("bare-like", "git-error"),
    ] {
        all.assert_refused(name, code);
    }
}

/// Git finds the directory by the name in the index, and the walk has the
/// name on the disk.
#[test]
fn a_submodule_directory_in_another_case_refuses_the_kit() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("case-submodule");
    if !stage.root.join("SEED").exists() {
        common::skip("file names differ by case here; skipping");
        return;
    }
    publish_submodules(&stage);
    let kit = stage.clone("kit");
    // A rename straight to the other case does nothing on some file systems.
    fs::rename(kit.join("sub"), kit.join("moved")).unwrap();
    fs::rename(kit.join("moved"), kit.join("Sub")).unwrap();
    write(&kit.join("Sub/new.txt"), "x\n");
    stage.kits(&[]).assert_refused("kit", "untracked");
}

/// With `core.ignorecase`, git status takes a path beside a submodule for the
/// submodule when only the case of a name differs.
#[test]
fn a_file_beside_a_submodule_in_another_case_refuses_the_kit() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("ignorecase");
    publish_submodules(&stage);
    let sub = stage.root.join("remotes/sub.git");
    let allow = "protocol.file.allow=always";
    let add = ["-c", allow, "submodule", "add", "-q"];
    let add = [&add[..], &[sub.to_str().unwrap(), "vendor/lib"]].concat();
    git(&stage.seed, &add);
    git(&stage.seed, &["commit", "-q", "-m", "Add vendor/lib"]);
    stage.publish("main");
    let set = |at: &Path, value: &str| {
        git(at, &["config", "core.ignorecase", value]);
    };
    let kit = |name: &str, value: &str| {
        let kit = stage.clone(name);
        set(&kit, value);
        kit
    };

    kit("clean", "true");
    fs::create_dir_all(kit("empty", "true").join("Sub/a")).unwrap();
    init_sub(&kit("clean-init", "true"));
    link_tree(&kit("clean-linked/repo", "true"), "work");
    let clean = ["clean", "empty", "clean-init", "clean-linked"];
    if stage.root.join("SEED").exists() {
        let all = stage.kits(&[]);
        clean.iter().for_each(|kit| all.assert_safe(kit));
        common::skip("file names do not differ by case here; skipping the rest");
        return;
    }

    let mut hidden = Vec::new();
    let mut hide = |kit: &'static str, work: PathBuf, file: &'static str| {
        write(&work.join(file), "x\n");
        hidden.push((kit, work, file));
    };
    for (name, value) in [("true", "true"), ("two", "2"), ("minus", "-1")] {
        hide(name, kit(name, value), "Sub/new.txt");
    }
    let bare = stage.clone("bare-key");
    let config = bare.join(".git/config");
    let text = fs::read_to_string(&config).unwrap();
    write(&config, &format!("{text}[core]\n\tignorecase\n"));
    hide("bare-key", bare, "Sub/new.txt");
    hide("file", kit("file", "true"), "SUB");
    hide("parent", kit("parent", "true"), "Vendor/lib/new.txt");
    hide("both", kit("both", "true"), "Vendor/LIB/a/new.txt");
    let skip = kit("skip", "true");
    git(&skip, &["update-index", "--skip-worktree", "sub"]);
    fs::remove_dir(skip.join("sub")).unwrap();
    hide("skip", skip, "Sub/new.txt");
    let init = kit("init", "true");
    init_sub(&init);
    hide("init", init, "Sub/new.txt");
    let inner = init_sub(&stage.clone("inner"));
    set(&inner, "true");
    hide("inner", inner, "Inner/new.txt");
    let linked = link_tree(&kit("linked/repo", "true"), "work");
    hide("linked", linked, "Sub/new.txt");
    // Only the linked work tree has the setting.
    let repo = stage.clone("own-config/repo");
    let linked = link_tree(&repo, "work");
    git(&repo, &["config", "extensions.worktreeConfig", "true"]);
    let own = ["config", "--worktree", "core.ignorecase", "true"];
    git(&linked, &own);
    hide("own-config", linked, "Sub/new.txt");

    // A repository on the way tracks the file.
    let to = kit("repo", "true").join("Vendor");
    let (hub, to_text) = (stage.bare("vendor"), to.to_str().unwrap());
    let hub = hub.to_str().unwrap();
    git(&stage.root, &["clone", "-q", hub, to_text]);
    commit(&to, "lib/s.txt", "s\n");
    git(&to, &["push", "-q", "origin", "HEAD:refs/heads/main"]);

    // Without the setting, git status decides.
    write(&stage.clone("unset").join("Sub/new.txt"), "x\n");
    write(&kit("off", "0").join("Sub/new.txt"), "x\n");
    let made = stage.clone("made");
    write(&made.join(".git/info/exclude"), "node_modules\n");
    write(&made.join("Sub/node_modules/x.js"), "x\n");

    for (kit, work, _) in &hidden {
        assert_eq!(git(work, &["status", "--porcelain"]), "", "{kit}");
    }
    let all = stage.kits(&[]);
    for (kit, _, file) in &hidden {
        assert_eq!(all.codes(kit), ["untracked"], "{kit}");
        assert!(all.detail(kit).contains(file), "{}", all.detail(kit));
    }
    for kit in clean.into_iter().chain(["repo", "made"]) {
        all.assert_safe(kit);
    }
    for kit in ["unset", "off"] {
        assert_eq!(all.codes(kit), ["untracked"], "{kit}");
    }
}

#[test]
fn submodules_with_more_work_trees_are_checked() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("submodule-trees");
    publish_submodules(&stage);
    let dir = |name: &str| stage.dir.join(name);

    // Two `.git` files for the repository of one submodule.
    init_sub(&stage.clone("pair/repo"));
    write(&dir("pair/a/.git"), "gitdir: ../repo/.git/modules/sub\n");
    write(&dir("pair/a/new.txt"), "x\n");

    // A copied work tree with a file in its submodule.
    for name in ["copy", "copy-empty"] {
        let repo = stage.clone(&format!("{name}/repo"));
        let to = dir(name).join("a");
        copy_tree(&repo, &to, "../repo/.git");
        fs::copy(repo.join(".gitmodules"), to.join(".gitmodules")).unwrap();
        fs::create_dir(to.join("sub")).unwrap();
    }
    write(&dir("copy/a/sub/new.txt"), "x\n");

    // A ref of a linked work tree of a submodule.
    for name in ["ref", "ref-live"] {
        let sub = init_sub(&stage.clone(&format!("{name}/repo")));
        let tree = dir(name).join("tree");
        let to = tree.to_str().unwrap();
        git(&sub, &["worktree", "add", "-q", "--detach", to, "HEAD"]);
        git(&sub, &["update-ref", "refs/worktree/x", "HEAD"]);
        let lone = lone_commit(&tree);
        let at = if name == "ref" { &*lone } else { "HEAD" };
        git(&tree, &["update-ref", "refs/worktree/x", at]);
    }

    let all = stage.kits(&[]);
    all.assert_refused("pair", "broken-repository");
    assert_eq!(all.codes("copy"), ["untracked"]);
    assert!(all.detail("copy").contains("sub/new.txt in a"));
    assert_eq!(all.codes("ref"), ["unconfirmed"]);
    let name = "worktrees/tree/refs/worktree/x";
    assert!(all.detail("ref").contains(name), "{}", all.detail("ref"));
    all.assert_safe("copy-empty");
    all.assert_safe("ref-live");
}

#[test]
fn a_verdict_of_an_earlier_check_is_not_used_again() {
    if !common::have_git() {
        return;
    }
    let stage = Stage::new("cache-version");
    stage.clone("kit");
    let state = stage.root.join("verdicts");
    let arg = format!("--state-dir={}", state.display());
    assert_eq!(cached(&stage.kits(&[&arg]), &["kit"]), [false]);
    assert_eq!(cached(&stage.kits(&[&arg]), &["kit"]), [true]);
    for version in 3..=4 {
        let mut changed = 0;
        for entry in fs::read_dir(&state).unwrap() {
            let path = entry.unwrap().path();
            let text = fs::read(&path).unwrap_or_default();
            let text = String::from_utf8(text).unwrap_or_default();
            if let Some(rest) = text.strip_prefix("rtrash kits 5 ") {
                write(&path, &format!("rtrash kits {version} {rest}"));
                changed += 1;
            }
        }
        assert_eq!(changed, 1);
        let all = stage.kits(&[&arg]);
        all.assert_safe("kit");
        assert_eq!(cached(&all, &["kit"]), [false], "{version}");
    }
}
