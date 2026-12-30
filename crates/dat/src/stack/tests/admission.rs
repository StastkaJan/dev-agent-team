use super::*;

#[test]
fn parse_ps_reads_labels() {
    // An open box has no proxy key label: the column is empty.
    let out = "ATLAS-1\tatlas\t10737418240\tdat-boxcache-atlas-0\t\ttrue\trunning\nX-2\tcalc\t1024\tdat-boxcache-calc-0\tbox-k2\tfalse\texited\n";
    let b = parse_ps(out);
    assert_eq!(b.len(), 2);
    assert_eq!(b[0], info("ATLAS-1", "atlas", 10, "dat-boxcache-atlas-0"));
    assert!(!b[1].running && !b[1].managed && b[1].proxy_key == "box-k2");
}

#[test]
fn admission_respects_budget_count_and_repo_cap() {
    let stack = compose_repo().stack.unwrap(); // max_boxes 2
    let l = Limits { budget: 13 << 30, max: 2 };
    assert!(matches!(admit(&[], "atlas", &stack, 10 << 30, &l), Admit::Volume(v) if v == "dat-boxcache-atlas-0"));
    let one = [info("A", "atlas", 10, "dat-boxcache-atlas-0")];
    assert!(matches!(admit(&one, "atlas", &stack, 10 << 30, &l), Admit::Wait(r) if r.contains("budget")));
    assert!(matches!(admit(&one, "atlas", &stack, 3 << 30, &l), Admit::Volume(v) if v == "dat-boxcache-atlas-1"));
    let two = [info("A", "calc", 1, "dat-boxcache-calc-0"), info("B", "calc", 1, "dat-boxcache-calc-1")];
    assert!(matches!(admit(&two, "atlas", &stack, 1 << 30, &l), Admit::Wait(r) if r.contains("boxes running")));
    let roomy = Limits { budget: 64 << 30, max: 5 };
    let mine = [info("A", "atlas", 1, "dat-boxcache-atlas-0"), info("B", "atlas", 1, "dat-boxcache-atlas-1")];
    assert!(matches!(admit(&mine, "atlas", &stack, 1 << 30, &roomy), Admit::Wait(r) if r.contains("max_boxes")));
}

#[test]
fn admission_names_holders_and_refuses_the_impossible() {
    let stack = compose_repo().stack.unwrap();
    let l = Limits { budget: 13 << 30, max: 2 };
    let mut gate = info("ACC-A", "atlas", 10, "dat-boxcache-atlas-0");
    gate.managed = false;
    let held = [gate, info("X-1", "calc", 1, "dat-boxcache-calc-0")];
    let Admit::Wait(r) = admit(&held, "atlas", &stack, 1 << 30, &l) else { panic!("should wait") };
    assert!(r.contains("held by ACC-A (unmanaged), X-1") && r.contains("dat stack down"), "{r}");
    let Admit::Never(r) = admit(&[], "atlas", &stack, 14 << 30, &l) else { panic!("over budget must never fit") };
    assert!(r.contains("boxes.memory_budget"), "{r}");
    assert!(matches!(admit(&[], "atlas", &stack, 1 << 30, &Limits { budget: 13 << 30, max: 0 }), Admit::Never(_)));
    let none = Stack { max_boxes: 0, ..stack.clone() };
    assert!(matches!(admit(&[], "atlas", &none, 1 << 30, &l), Admit::Never(_)));
}

#[test]
fn boxes_of_another_root_on_this_docker_say_so() {
    let tmp = tempfile::tempdir().unwrap();
    let mut b = info("K-1", "r", 2, "v0");
    b.root = String::new();
    assert_eq!(machine(tmp.path(), &b), "local");
    b.root = format!("<no value>\t{}", tmp.path().display());
    assert_eq!(machine(tmp.path(), &b), "local");
    b.root = "someone-else\t/elsewhere".into();
    assert_eq!(machine(tmp.path(), &b), "other-root");
}

#[test]
fn ls_marks_manual_boxes_and_prints_the_budget() {
    let mut b = info("K-1", "r", 2, "v0");
    assert_eq!(ls_line("local", &b), "local\tK-1\tr\t2.0 GiB\tv0\trunning");
    b.managed = false;
    assert!(ls_line("local", &b).ends_with("\t(manual: `dat stack down K-1`)"), "{}", ls_line("local", &b));
    let l = Limits { budget: 8 << 30, max: 3 };
    assert_eq!(budget_line(&[b, info("K-2", "r", 1, "v1")], &l), "budget 8.0 GiB, used 3.0 GiB, boxes 2/3");
}

#[test]
fn budget_defaults_to_half_of_ram() {
    assert_eq!(mem_total("MemTotal:       28490000 kB\nMemFree: 1 kB\n"), Some(28490000 * 1024));
    let l = limits(&crate::profile::Boxes { memory_budget: Some("16g".into()), max: 3 }).unwrap();
    assert_eq!((l.budget, l.max), (16 << 30, 3));
    assert!(limits(&Default::default()).unwrap().budget > 0);
}
