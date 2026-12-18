use super::*;

fn task(estimate: Option<i64>, prerequisites: &[&str]) -> TaskInput {
    TaskInput {
        prerequisites: prerequisites.iter().map(|s| s.to_string()).collect(),
        estimate,
        ..TaskInput::default()
    }
}

fn acceptance_input() -> ScheduleInput {
    let mut tasks = BTreeMap::new();
    tasks.insert(
        "A".into(),
        TaskInput {
            title: Some("A".into()),
            estimate: Some(2),
            ..Default::default()
        },
    );
    tasks.insert(
        "B".into(),
        TaskInput {
            title: Some("B".into()),
            estimate: Some(3),
            prerequisites: vec!["A".into()],
            ..Default::default()
        },
    );
    tasks.insert(
        "C".into(),
        TaskInput {
            title: Some("C".into()),
            estimate: Some(4),
            prerequisites: vec!["A".into()],
            ..Default::default()
        },
    );
    tasks.insert(
        "D".into(),
        TaskInput {
            title: Some("D".into()),
            estimate: Some(1),
            prerequisites: vec!["B".into(), "C".into()],
            ..Default::default()
        },
    );
    ScheduleInput {
        schema: Some("test".into()),
        source: SourceRef {
            desktop: Some("fpl".into()),
            book: Some("fpl/avery/marbles".into()),
            project: Some("fixture".into()),
            ..Default::default()
        },
        project_release: Some(0),
        deadline: None,
        calendar: Calendar::default(),
        timezone: "UTC".into(),
        tasks,
    }
}

#[test]
fn acceptance_fixture_exact_schedule_and_critical_path() {
    let out = schedule(&acceptance_input());
    assert_eq!(out.nodes["A"].planned_start, Some(0));
    assert_eq!(out.nodes["A"].planned_finish, Some(2));
    assert_eq!(out.nodes["B"].planned_start, Some(2));
    assert_eq!(out.nodes["B"].planned_finish, Some(5));
    assert_eq!(out.nodes["C"].planned_start, Some(2));
    assert_eq!(out.nodes["C"].planned_finish, Some(6));
    assert_eq!(out.nodes["D"].planned_start, Some(6));
    assert_eq!(out.nodes["D"].planned_finish, Some(7));
    assert_eq!(out.nodes["A"].total_float, Some(0));
    assert_eq!(out.nodes["B"].total_float, Some(1));
    assert_eq!(out.nodes["C"].total_float, Some(0));
    assert_eq!(out.nodes["D"].total_float, Some(0));
    assert_eq!(out.critical_path, vec!["A", "C", "D"]);
    assert_eq!(out.critical_tasks, vec!["A", "C", "D"]);
    assert!(!out.nodes["B"].critical);
    assert_eq!(out.unscheduled.len(), 0);
    assert!(out.diagnostics.is_empty());
}

#[test]
fn negative_float_reports_impossible_deadline() {
    let mut input = acceptance_input();
    input.deadline = Some(6);
    let out = schedule(&input);
    assert_eq!(out.nodes["D"].latest_finish, Some(6));
    assert_eq!(out.nodes["D"].latest_start, Some(5));
    assert_eq!(out.nodes["D"].total_float, Some(-1));
    assert_eq!(out.nodes["B"].total_float, Some(0));
}

#[test]
fn zero_duration_milestones_are_explicit_and_other_zero_is_malformed() {
    let mut tasks = BTreeMap::new();
    tasks.insert("A".into(), task(Some(2), &[]));
    tasks.insert(
        "M".into(),
        TaskInput {
            milestone: true,
            prerequisites: vec!["A".into()],
            ..Default::default()
        },
    );
    tasks.insert("Z".into(), task(Some(0), &[]));
    tasks.insert("N".into(), task(Some(-1), &[]));
    let input = ScheduleInput {
        tasks,
        ..acceptance_input()
    };
    let out = schedule(&input);
    assert!(out.nodes["M"].scheduled);
    assert_eq!(out.nodes["M"].planned_start, Some(2));
    assert_eq!(out.nodes["M"].planned_finish, Some(2));
    assert_eq!(
        out.nodes["Z"].unscheduled_reason,
        Some(UnscheduledReason::MalformedDuration)
    );
    assert_eq!(
        out.nodes["N"].unscheduled_reason,
        Some(UnscheduledReason::MalformedDuration)
    );
    assert!(
        out.diagnostics
            .iter()
            .any(|d| matches!(d, Diagnostic::MalformedDuration { task, .. } if task == "Z"))
    );
    assert!(
        out.diagnostics
            .iter()
            .any(|d| matches!(d, Diagnostic::MalformedDuration { task, .. } if task == "N"))
    );
}

#[test]
fn dependency_cycles_are_detected_and_blocked() {
    let mut tasks = BTreeMap::new();
    tasks.insert("A".into(), task(Some(1), &["B"]));
    tasks.insert("B".into(), task(Some(1), &["A"]));
    tasks.insert("C".into(), task(Some(1), &["B"]));
    let input = ScheduleInput {
        tasks,
        ..acceptance_input()
    };
    let out = schedule(&input);
    let cycle = out
        .diagnostics
        .iter()
        .find_map(|d| match d {
            Diagnostic::Cycle { ids } => Some(ids.clone()),
            _ => None,
        })
        .expect("cycle diagnostic");
    assert_eq!(cycle, vec!["A", "B"]);
    assert_eq!(
        out.nodes["A"].unscheduled_reason,
        Some(UnscheduledReason::Cycle)
    );
    assert_eq!(
        out.nodes["B"].unscheduled_reason,
        Some(UnscheduledReason::Cycle)
    );
    assert_eq!(
        out.nodes["C"].unscheduled_reason,
        Some(UnscheduledReason::CycleBlocked)
    );
    assert!(out.nodes.values().all(|n| !n.scheduled));
    assert!(to_mu_dag(&out, "dag", "DAG", "sample").is_err());
}

#[test]
fn unresolved_references_and_missing_parents_stay_visible() {
    let mut tasks = BTreeMap::new();
    tasks.insert(
        "A".into(),
        TaskInput {
            estimate: Some(1),
            prerequisites: vec!["ghost".into()],
            parent: Some("no-epic".into()),
            ..Default::default()
        },
    );
    tasks.insert(
        "B".into(),
        TaskInput {
            estimate: Some(1),
            prerequisites: vec!["A".into()],
            ..Default::default()
        },
    );
    let input = ScheduleInput {
        tasks,
        ..acceptance_input()
    };
    let out = schedule(&input);
    assert_eq!(
        out.nodes["A"].unscheduled_reason,
        Some(UnscheduledReason::UnresolvedPrerequisite)
    );
    assert_eq!(
        out.nodes["B"].unscheduled_reason,
        Some(UnscheduledReason::PrerequisiteUnscheduled)
    );
    assert!(out.diagnostics.iter().any(|d| matches!(d, Diagnostic::UnresolvedPrerequisite { task, prerequisite } if task == "A" && prerequisite == "ghost")));
    assert!(out.diagnostics.iter().any(|d| matches!(d, Diagnostic::MissingParent { task, parent } if task == "A" && parent == "no-epic")));
}

#[test]
fn partial_snapshot_stays_partial_and_unresolved_is_unscheduled() {
    let mut input = acceptance_input();
    input.source.partial = true;
    input.source.note = Some("page 1 of N".into());
    let mut task_c = TaskInput {
        estimate: Some(4),
        prerequisites: vec!["A".into(), "outside-page".into()],
        ..Default::default()
    };
    task_c.parent = Some("A".into());
    input.tasks.insert("C".into(), task_c);
    let out = schedule(&input);
    assert!(out.partial);
    assert!(
        out.diagnostics
            .iter()
            .any(|d| matches!(d, Diagnostic::PartialSnapshot { .. }))
    );
    assert_eq!(
        out.nodes["C"].unscheduled_reason,
        Some(UnscheduledReason::UnresolvedPrerequisite)
    );
    assert_eq!(
        out.nodes["D"].unscheduled_reason,
        Some(UnscheduledReason::PrerequisiteUnscheduled)
    );
    assert!(!serde_json::to_string(&out).unwrap().contains("sensitive"));
}

#[test]
fn missing_estimates_remain_unscheduled_never_zero() {
    let mut tasks = BTreeMap::new();
    tasks.insert("A".into(), task(None, &[]));
    tasks.insert("B".into(), task(Some(1), &["A"]));
    let input = ScheduleInput {
        tasks,
        ..acceptance_input()
    };
    let out = schedule(&input);
    assert_eq!(
        out.nodes["A"].unscheduled_reason,
        Some(UnscheduledReason::MissingEstimate)
    );
    assert_eq!(out.nodes["A"].planned_start, None);
    assert_eq!(out.nodes["A"].planned_finish, None);
    assert_eq!(
        out.nodes["B"].unscheduled_reason,
        Some(UnscheduledReason::PrerequisiteUnscheduled)
    );
    assert_eq!(out.unscheduled, vec!["A", "B"]);
    assert!(
        out.diagnostics
            .iter()
            .any(|d| matches!(d, Diagnostic::MissingEstimate { task } if task == "A"))
    );
}

#[test]
fn actuals_are_separate_from_planned_and_status_is_verbatim() {
    let mut input = acceptance_input();
    let a = input.tasks.get_mut("A").unwrap();
    a.status = Some("closed".into());
    a.actual_start = Some(-1);
    a.actual_finish = Some(1);
    a.authoritative_ready = Some(false);
    a.authoritative_blocked = Some(false);
    let out = schedule(&input);
    let node = &out.nodes["A"];
    assert_eq!(node.planned_start, Some(0));
    assert_eq!(node.planned_finish, Some(2));
    assert_eq!(node.actual_start, Some(-1));
    assert_eq!(node.actual_finish, Some(1));
    assert_eq!(node.status.as_deref(), Some("closed"));
    assert_eq!(node.authoritative_ready, Some(false));

    let gantt = to_mu_gantt(&out, "gantt", "Fixture", "sample");
    let spans = gantt["spans"].as_array().unwrap();
    assert!(
        spans
            .iter()
            .any(|s| s["id"] == "A:actual" && s["start"] == -1.0 && s["end"] == 1.0)
    );
    assert!(
        spans
            .iter()
            .any(|s| s["id"] == "A:planned" && s["start"] == 0.0 && s["end"] == 2.0)
    );
}

#[test]
fn deterministic_ties_and_parent_rollup() {
    let mut tasks = BTreeMap::new();
    tasks.insert("B".into(), task(Some(1), &[]));
    tasks.insert("A".into(), task(Some(2), &[]));
    tasks.insert("C".into(), task(Some(3), &["A", "B"]));
    tasks.insert(
        "M".into(),
        TaskInput {
            milestone: true,
            parent: Some("E".into()),
            prerequisites: vec!["C".into()],
            ..Default::default()
        },
    );
    tasks.insert(
        "U".into(),
        TaskInput {
            parent: Some("E".into()),
            ..Default::default()
        },
    );
    tasks.insert(
        "E".into(),
        TaskInput {
            parent: None,
            ..Default::default()
        },
    );
    tasks.insert(
        "Z".into(),
        TaskInput {
            parent: Some("E".into()),
            prerequisites: vec!["A".into(), "B".into()],
            estimate: Some(1),
            ..Default::default()
        },
    );
    let input = ScheduleInput {
        tasks,
        ..acceptance_input()
    };
    let first = schedule(&input);
    let second = schedule(&input);
    assert_eq!(first, second);
    assert_eq!(first.order, vec!["A", "B", "C", "E", "M", "U", "Z"]);
    assert_eq!(first.nodes["C"].planned_start, Some(2));
    assert_eq!(first.nodes["C"].planned_finish, Some(5));
    let rollup = &first.rollups["E"];
    assert_eq!(rollup.start, Some(2));
    assert_eq!(rollup.finish, Some(5));
    assert_eq!(rollup.scheduled_children, 2);
    assert_eq!(rollup.unscheduled_children, 1);
    assert_eq!(rollup.milestones, 1);
}

#[test]
fn business_calendar_holidays_and_timezone_contract() {
    let mut tasks = BTreeMap::new();
    tasks.insert("A".into(), task(Some(1), &[]));
    tasks.insert("B".into(), task(Some(1), &["A"]));
    tasks.insert(
        "S".into(),
        TaskInput {
            release: Some(5),
            estimate: Some(1),
            ..Default::default()
        },
    );
    let mut holidays = BTreeSet::new();
    holidays.insert(2);
    let input = ScheduleInput {
        tasks,
        calendar: Calendar {
            convention: CalendarConvention::Business,
            weekend_days: vec![5, 6],
            holidays,
        },
        timezone: "America/Los_Angeles".into(),
        ..acceptance_input()
    };
    let out = schedule(&input);
    assert_eq!(out.timezone, "America/Los_Angeles");
    assert_eq!(out.nodes["A"].planned_start, Some(0));
    assert_eq!(out.nodes["A"].planned_finish, Some(1));
    // Day 2 is a holiday; B reaches Thursday day 3.
    assert_eq!(out.nodes["B"].planned_start, Some(1));
    assert_eq!(out.nodes["B"].planned_finish, Some(3));
    // Day 5 is Saturday; release aligns to Monday day 7 and finishes day 8.
    assert_eq!(out.nodes["S"].planned_start, Some(7));
    assert_eq!(out.nodes["S"].planned_finish, Some(8));
    assert_eq!(out.nodes["B"].total_float, Some(3));
}

#[test]
fn filtered_rows_keep_boundary_prerequisite_constraints() {
    let out = schedule(&acceptance_input());
    let keep: BTreeSet<String> = ["B", "C", "D"].into_iter().map(str::to_string).collect();
    let view = filter_schedule(&out, &keep);
    assert_eq!(view.nodes, vec!["B", "C", "D"]);
    assert_eq!(view.external_prerequisites, vec!["A"]);
    assert!(view.edges.iter().any(|e| e.from == "A" && e.to == "B"));
    assert!(view.edges.iter().any(|e| e.from == "A" && e.to == "C"));
    assert!(view.edges.iter().any(|e| e.from == "B" && e.to == "D"));
}

#[test]
fn revision_change_recalculates_only_affected_descendants() {
    let input = acceptance_input();
    let mut with_unrelated = input.clone();
    with_unrelated.tasks.insert(
        "U".into(),
        TaskInput {
            estimate: Some(5),
            release: Some(1),
            ..Default::default()
        },
    );
    let previous = schedule(&with_unrelated);
    let changed = vec!["A".to_string()];
    assert_eq!(
        affected_descendants(&with_unrelated, &changed),
        BTreeSet::from(["A".into(), "B".into(), "C".into(), "D".into()])
    );
    let mut updated = with_unrelated.clone();
    updated.tasks.get_mut("A").unwrap().estimate = Some(4);
    updated.tasks.get_mut("A").unwrap().revision = Some("2".into());
    let (next, affected) = recalculate(&previous, &updated, &changed);
    assert!(!affected.contains("U"));
    assert_eq!(next.nodes["A"].planned_finish, Some(4));
    assert_eq!(next.nodes["B"].planned_start, Some(4));
    assert_eq!(next.nodes["C"].planned_finish, Some(8));
    assert_eq!(next.nodes["D"].planned_finish, Some(9));
    assert_eq!(next.nodes["U"], previous.nodes["U"]);
}

#[test]
fn marbles_map_tree_adapter_preserves_identity_and_unknowns() {
    let snapshot = json!({
        "schema": "fpl.marbles.snapshot.v1",
        "scope": {"desktop": "fpl", "book": "fpl/avery/marbles", "project": "demo"},
        "revision": 42,
        "partial": true,
        "tasks": [
            {"id": "E", "title": "Epic", "issue_type": "epic", "status": "open", "parent": null, "dependencies": [], "revision": 1},
            {"id": "A", "title": "A", "status": "closed", "parent": "E", "dependencies": [], "revision": 2, "metadata": {"schedule": {"estimate_days": 2, "actual_start": -1, "actual_finish": 1}}},
            {"id": "B", "title": "B", "status": "open", "parent": "E", "dependencies": [{"depends_on_id": "A"}], "revision": 3, "metadata": {"estimate_days": 3}},
            {"id": "C", "title": "C", "status": "open", "parent": "E", "dependencies": [{"depends_on_id": "A"}], "revision": 4},
            {"id": "D", "title": "D", "status": "blocked", "parent": "E", "dependencies": [{"depends_on_id": "B"}, {"depends_on_id": "C"}], "revision": 5, "metadata": {"estimate_days": 1}},
            {"id": "M", "title": "Milestone", "status": "open", "parent": "E", "dependencies": [{"depends_on_id": "A"}], "revision": 6, "metadata": {"schedule": {"milestone": true}}}
        ]
    });
    let input = from_marbles_snapshot(&snapshot).expect("snapshot");
    assert_eq!(input.source.desktop.as_deref(), Some("fpl"));
    assert_eq!(input.source.book.as_deref(), Some("fpl/avery/marbles"));
    assert_eq!(input.source.revision.as_deref(), Some("42"));
    assert!(input.source.partial);
    let out = schedule(&input);
    assert_eq!(out.nodes["A"].revision.as_deref(), Some("2"));
    assert_eq!(out.nodes["A"].parent.as_deref(), Some("E"));
    assert_eq!(out.nodes["B"].prerequisites, vec!["A"]);
    assert_eq!(out.nodes["A"].planned_finish, Some(2));
    assert_eq!(out.nodes["B"].planned_finish, Some(5));
    assert_eq!(out.nodes["M"].planned_start, Some(2));
    assert_eq!(out.nodes["M"].planned_finish, Some(2));
    assert_eq!(
        out.nodes["C"].unscheduled_reason,
        Some(UnscheduledReason::MissingEstimate)
    );
    assert_eq!(
        out.nodes["D"].unscheduled_reason,
        Some(UnscheduledReason::PrerequisiteUnscheduled)
    );
    assert_eq!(out.nodes["A"].actual_start, Some(-1));
    assert_eq!(out.nodes["A"].actual_finish, Some(1));
    assert_eq!(out.nodes["D"].status.as_deref(), Some("blocked"));
}

#[test]
fn mu_gantt_and_dag_contract() {
    let mut input = acceptance_input();
    input.source.partial = false;
    let out = schedule(&input);
    let gantt = to_mu_gantt(&out, "redux-gantt", "Redux DAG → Gantt", "sample");
    assert_eq!(gantt["schema_version"], 2);
    assert_eq!(gantt["kind"], "span_timeline");
    assert_eq!(gantt["style"], "gantt");
    assert_eq!(gantt["data"]["state"], "ready");
    assert_eq!(gantt["spans"].as_array().unwrap().len(), 4);
    assert!(
        gantt["spans"]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["id"].as_str().unwrap().ends_with(":planned"))
    );
    let dag = to_mu_dag(&out, "redux-dag", "Redux dependencies", "sample").expect("dag");
    assert_eq!(dag["kind"], "dag_graph");
    assert_eq!(dag["nodes"].as_array().unwrap().len(), 4);
    assert_eq!(dag["edges"].as_array().unwrap().len(), 4);
    assert!(
        dag["edges"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["from"] == "A" && e["to"] == "C" && e["heat"] == 1.0)
    );
    assert!(
        dag["edges"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["from"] == "B" && e["to"] == "D" && e["heat"] == 0.5)
    );
    let partial_input = ScheduleInput {
        source: SourceRef {
            partial: true,
            note: Some("page".into()),
            ..Default::default()
        },
        ..input
    };
    let partial = schedule(&partial_input);
    assert_eq!(
        to_mu_gantt(&partial, "g", "G", "sample")["data"]["state"],
        "partial"
    );
    assert_eq!(
        to_mu_dag(&partial, "d", "D", "sample").unwrap()["data"]["state"],
        "partial"
    );
}
