//! Pure, deterministic precedence scheduling and Mu graph projection.
//!
//! This crate owns no task storage, HTTP, daemon or registry. It turns a
//! canonical ID-keyed task map plus explicit parent/prerequisite references
//! into an earliest schedule, backward float, critical path, epic rollups and
//! renderer-neutral Mu `span_timeline` / `dag_graph` widget specs. Callers
//! (Marbles adapter, Loam command, Canvas/Hysteresis binder) own I/O and ACLs.
//!
//! Time is an integer axis in days (day 0 is the project origin). A timezone
//! string is carried through for display only; precedence math is timezone
//! independent. `CalendarConvention::Calendar` uses every day. `Business`
//! skips configured weekend days (0 = Monday .. 6 = Sunday) and holidays.
//! Milestones are explicit zero-duration nodes; missing estimates remain
//! unscheduled and are never coerced to zero.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const SCHEDULE_SCHEMA: &str = "soil.schedule.v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CalendarConvention {
    #[default]
    Calendar,
    Business,
}

fn default_weekend_days() -> Vec<u8> {
    vec![5, 6]
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Calendar {
    #[serde(default)]
    pub convention: CalendarConvention,
    #[serde(default = "default_weekend_days")]
    pub weekend_days: Vec<u8>,
    #[serde(default)]
    pub holidays: BTreeSet<i64>,
}

impl Default for Calendar {
    fn default() -> Self {
        Self {
            convention: CalendarConvention::Calendar,
            weekend_days: default_weekend_days(),
            holidays: BTreeSet::new(),
        }
    }
}

impl Calendar {
    fn working_day(&self, day: i64) -> bool {
        if self.convention == CalendarConvention::Calendar {
            return true;
        }
        if self.holidays.contains(&day) {
            return false;
        }
        let weekday = day.rem_euclid(7) as u8;
        !self.weekend_days.contains(&weekday)
    }

    fn align_forward(&self, mut day: i64) -> i64 {
        if self.convention == CalendarConvention::Calendar {
            return day;
        }
        for _ in 0..=self.holidays.len() + 14 {
            if self.working_day(day) {
                return day;
            }
            day += 1;
        }
        day
    }

    fn add_duration(&self, start: i64, duration: i64) -> i64 {
        if duration <= 0 {
            return start;
        }
        if self.convention == CalendarConvention::Calendar {
            return start + duration;
        }
        let mut day = start;
        let mut remaining = duration;
        while remaining > 0 {
            day += 1;
            if self.working_day(day) {
                remaining -= 1;
            }
        }
        day
    }

    fn working_difference(&self, earliest: i64, latest: i64) -> i64 {
        if self.convention == CalendarConvention::Calendar || earliest == latest {
            return latest - earliest;
        }
        if latest > earliest {
            let mut day = earliest;
            let mut count = 0;
            while day < latest {
                day += 1;
                if self.working_day(day) {
                    count += 1;
                }
            }
            count
        } else {
            let mut day = earliest;
            let mut count = 0;
            while day > latest {
                day -= 1;
                if self.working_day(day) {
                    count -= 1;
                }
            }
            count
        }
    }

    fn sub_duration(&self, finish: i64, duration: i64) -> i64 {
        if duration <= 0 {
            return finish;
        }
        if self.convention == CalendarConvention::Calendar {
            return finish - duration;
        }
        let mut day = finish;
        let mut remaining = duration;
        while remaining > 0 {
            day -= 1;
            if self.working_day(day) {
                remaining -= 1;
            }
        }
        day
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceRef {
    #[serde(default)]
    pub desktop: Option<String>,
    #[serde(default)]
    pub book: Option<String>,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub revision: Option<String>,
    /// A partial/paginated snapshot must stay visibly partial. The scheduler
    /// never infers global readiness from a subset.
    #[serde(default)]
    pub partial: bool,
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskInput {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub owner: Option<String>,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub parent: Option<String>,
    /// Typed prerequisite edges: IDs that must finish before this task starts.
    /// Membership (`parent`) is deliberately a separate field.
    #[serde(default)]
    pub prerequisites: Vec<String>,
    /// Planned duration in the schedule's day axis. Unknown is `None`.
    #[serde(default)]
    pub estimate: Option<i64>,
    /// Explicit zero-duration milestone. A non-milestone zero estimate is malformed.
    #[serde(default)]
    pub milestone: bool,
    /// Optional task-level release day (in addition to project release).
    #[serde(default)]
    pub release: Option<i64>,
    #[serde(default)]
    pub actual_start: Option<i64>,
    #[serde(default)]
    pub actual_finish: Option<i64>,
    #[serde(default)]
    pub revision: Option<String>,
    #[serde(default)]
    pub evidence: Vec<String>,
    /// Authoritative backend state, copied verbatim. The scheduler never
    /// computes readiness from UI observations.
    #[serde(default)]
    pub authoritative_ready: Option<bool>,
    #[serde(default)]
    pub authoritative_blocked: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleInput {
    #[serde(default)]
    pub schema: Option<String>,
    #[serde(default)]
    pub source: SourceRef,
    #[serde(default)]
    pub project_release: Option<i64>,
    #[serde(default)]
    pub deadline: Option<i64>,
    #[serde(default)]
    pub calendar: Calendar,
    #[serde(default)]
    pub timezone: String,
    pub tasks: BTreeMap<String, TaskInput>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnscheduledReason {
    MissingEstimate,
    MalformedDuration,
    UnresolvedPrerequisite,
    PrerequisiteUnscheduled,
    Cycle,
    CycleBlocked,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Diagnostic {
    MissingEstimate { task: String },
    MalformedDuration { task: String, detail: String },
    UnresolvedPrerequisite { task: String, prerequisite: String },
    MissingParent { task: String, parent: String },
    Cycle { ids: Vec<String> },
    PartialSnapshot { detail: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduledNode {
    pub id: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub owner: Option<String>,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub parent: Option<String>,
    #[serde(default)]
    pub revision: Option<String>,
    #[serde(default)]
    pub evidence: Vec<String>,
    pub prerequisites: Vec<String>,
    pub milestone: bool,
    #[serde(default)]
    pub duration: Option<i64>,
    pub scheduled: bool,
    #[serde(default)]
    pub unscheduled_reason: Option<UnscheduledReason>,
    #[serde(default)]
    pub planned_start: Option<i64>,
    #[serde(default)]
    pub planned_finish: Option<i64>,
    #[serde(default)]
    pub actual_start: Option<i64>,
    #[serde(default)]
    pub actual_finish: Option<i64>,
    #[serde(default)]
    pub earliest_start: Option<i64>,
    #[serde(default)]
    pub earliest_finish: Option<i64>,
    #[serde(default)]
    pub latest_start: Option<i64>,
    #[serde(default)]
    pub latest_finish: Option<i64>,
    #[serde(default)]
    pub total_float: Option<i64>,
    pub critical: bool,
    #[serde(default)]
    pub authoritative_ready: Option<bool>,
    #[serde(default)]
    pub authoritative_blocked: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DependencyEdge {
    pub from: String,
    pub to: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParentEdge {
    pub child: String,
    pub parent: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpicRollup {
    #[serde(default)]
    pub start: Option<i64>,
    #[serde(default)]
    pub finish: Option<i64>,
    pub scheduled_children: usize,
    pub unscheduled_children: usize,
    pub milestones: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleOutput {
    pub schema: String,
    pub source: SourceRef,
    pub partial: bool,
    pub project_release: i64,
    #[serde(default)]
    pub deadline: Option<i64>,
    pub calendar: Calendar,
    pub timezone: String,
    /// Deterministic topological order (stable tie-break by canonical ID).
    pub order: Vec<String>,
    pub nodes: BTreeMap<String, ScheduledNode>,
    pub edges: Vec<DependencyEdge>,
    pub parent_edges: Vec<ParentEdge>,
    pub rollups: BTreeMap<String, EpicRollup>,
    pub critical_path: Vec<String>,
    pub critical_tasks: Vec<String>,
    pub unscheduled: Vec<String>,
    pub diagnostics: Vec<Diagnostic>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilteredView {
    pub nodes: Vec<String>,
    /// Includes boundary prerequisite edges to filtered-out rows so a filter
    /// never silently erases a constraint.
    pub edges: Vec<DependencyEdge>,
    pub external_prerequisites: Vec<String>,
}

/// Stable IDs that must be recalculated after a task revision or estimate
/// change: the changed task(s) plus every transitive dependent.
pub fn affected_descendants(input: &ScheduleInput, changed: &[String]) -> BTreeSet<String> {
    let mut reverse: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (id, task) in &input.tasks {
        for prerequisite in &task.prerequisites {
            if input.tasks.contains_key(prerequisite) {
                reverse
                    .entry(prerequisite.as_str())
                    .or_default()
                    .push(id.as_str());
            }
        }
    }
    let mut affected = BTreeSet::new();
    let mut stack: Vec<String> = changed
        .iter()
        .filter(|id| input.tasks.contains_key(*id))
        .cloned()
        .collect();
    while let Some(id) = stack.pop() {
        if !affected.insert(id.clone()) {
            continue;
        }
        if let Some(children) = reverse.get(id.as_str()) {
            for child in children {
                stack.push((*child).to_string());
            }
        }
    }
    affected
}

/// Deterministic recalculation result. Node times are only replaced for the
/// changed task and its transitive dependents; unrelated rows stay identical.
pub fn recalculate(
    previous: &ScheduleOutput,
    input: &ScheduleInput,
    changed: &[String],
) -> (ScheduleOutput, BTreeSet<String>) {
    let affected = affected_descendants(input, changed);
    let mut next = schedule(input);
    for (id, node) in previous.nodes.iter() {
        if !affected.contains(id)
            && let Some(slot) = next.nodes.get_mut(id)
        {
            *slot = node.clone();
        }
    }
    (next, affected)
}

fn tarjan_cycle_nodes(
    ids: &BTreeSet<String>,
    prerequisites: &BTreeMap<String, Vec<String>>,
) -> BTreeSet<String> {
    struct State {
        index: usize,
        indices: BTreeMap<String, usize>,
        low: BTreeMap<String, usize>,
        stack: Vec<String>,
        on_stack: BTreeSet<String>,
        cycles: BTreeSet<String>,
    }
    fn visit(
        node: &str,
        ids: &BTreeSet<String>,
        prerequisites: &BTreeMap<String, Vec<String>>,
        state: &mut State,
    ) {
        let idx = state.index;
        state.index += 1;
        state.indices.insert(node.to_string(), idx);
        state.low.insert(node.to_string(), idx);
        state.stack.push(node.to_string());
        state.on_stack.insert(node.to_string());
        for prerequisite in prerequisites.get(node).into_iter().flatten() {
            if !ids.contains(prerequisite) {
                continue;
            }
            if !state.indices.contains_key(prerequisite) {
                visit(prerequisite, ids, prerequisites, state);
                let low_child = state.low[prerequisite];
                let low_node = state.low[node];
                state.low.insert(node.to_string(), low_node.min(low_child));
            } else if state.on_stack.contains(prerequisite) {
                let low_node = state.low[node];
                let idx_pre = state.indices[prerequisite];
                state.low.insert(node.to_string(), low_node.min(idx_pre));
            }
        }
        if state.low[node] == state.indices[node] {
            let mut component = Vec::new();
            while let Some(top) = state.stack.pop() {
                state.on_stack.remove(&top);
                component.push(top.clone());
                if top == node {
                    break;
                }
            }
            let self_loop = component.len() == 1
                && prerequisites
                    .get(node)
                    .is_some_and(|list| list.iter().any(|p| p == node));
            if component.len() > 1 || self_loop {
                state.cycles.extend(component);
            }
        }
    }
    let mut state = State {
        index: 0,
        indices: BTreeMap::new(),
        low: BTreeMap::new(),
        stack: Vec::new(),
        on_stack: BTreeSet::new(),
        cycles: BTreeSet::new(),
    };
    for id in ids {
        if !state.indices.contains_key(id) {
            visit(id, ids, prerequisites, &mut state);
        }
    }
    state.cycles
}

pub fn schedule(input: &ScheduleInput) -> ScheduleOutput {
    let ids: BTreeSet<String> = input.tasks.keys().cloned().collect();
    let project_release = input.project_release.unwrap_or(0);
    let aligned_release = input.calendar.align_forward(project_release);
    let mut diagnostics = Vec::new();
    if input.source.partial {
        diagnostics.push(Diagnostic::PartialSnapshot {
            detail: input.source.note.clone().unwrap_or_else(|| {
                "source snapshot is partial; unresolved references remain unscheduled".into()
            }),
        });
    }

    let mut edges = Vec::new();
    let mut parent_edges = Vec::new();
    let mut prerequisites: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut dependents: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut unresolved_tasks: BTreeSet<String> = BTreeSet::new();

    for (id, task) in &input.tasks {
        let mut existing = Vec::new();
        for prerequisite in &task.prerequisites {
            edges.push(DependencyEdge {
                from: prerequisite.clone(),
                to: id.clone(),
            });
            if !ids.contains(prerequisite) {
                diagnostics.push(Diagnostic::UnresolvedPrerequisite {
                    task: id.clone(),
                    prerequisite: prerequisite.clone(),
                });
                unresolved_tasks.insert(id.clone());
            } else {
                existing.push(prerequisite.clone());
                dependents
                    .entry(prerequisite.clone())
                    .or_default()
                    .push(id.clone());
            }
        }
        existing.sort();
        existing.dedup();
        prerequisites.insert(id.clone(), existing);
        if let Some(parent) = &task.parent {
            parent_edges.push(ParentEdge {
                child: id.clone(),
                parent: parent.clone(),
            });
            if !ids.contains(parent) {
                diagnostics.push(Diagnostic::MissingParent {
                    task: id.clone(),
                    parent: parent.clone(),
                });
            }
        }
    }
    parent_edges.sort_by(|a, b| (&a.child, &a.parent).cmp(&(&b.child, &b.parent)));
    edges.sort_by(|a, b| (&a.from, &a.to).cmp(&(&b.from, &b.to)));
    for children in dependents.values_mut() {
        children.sort();
        children.dedup();
    }

    // Deterministic topological order via Kahn's algorithm with canonical-ID tie-break.
    let mut indegree: BTreeMap<String, usize> = ids
        .iter()
        .map(|id| (id.clone(), prerequisites.get(id).map_or(0, Vec::len)))
        .collect();
    let mut ready: BTreeSet<String> = indegree
        .iter()
        .filter(|(_, degree)| **degree == 0)
        .map(|(id, _)| id.clone())
        .collect();
    let mut order = Vec::new();
    while let Some(id) = ready.pop_first() {
        order.push(id.clone());
        if let Some(children) = dependents.get(&id) {
            for child in children {
                if let Some(degree) = indegree.get_mut(child) {
                    *degree = degree.saturating_sub(1);
                    if *degree == 0 {
                        ready.insert(child.clone());
                    }
                }
            }
        }
    }
    let leftover: BTreeSet<String> = ids
        .iter()
        .filter(|id| !order.contains(id))
        .cloned()
        .collect();
    let cycle_nodes = tarjan_cycle_nodes(&leftover, &prerequisites);
    if !cycle_nodes.is_empty() {
        diagnostics.push(Diagnostic::Cycle {
            ids: cycle_nodes.iter().cloned().collect(),
        });
    }

    let mut nodes: BTreeMap<String, ScheduledNode> = BTreeMap::new();
    for (id, task) in &input.tasks {
        nodes.insert(
            id.clone(),
            ScheduledNode {
                id: id.clone(),
                title: task.title.clone(),
                status: task.status.clone(),
                owner: task.owner.clone(),
                project: task.project.clone(),
                parent: task.parent.clone(),
                revision: task.revision.clone(),
                evidence: task.evidence.clone(),
                prerequisites: prerequisites.get(id).cloned().unwrap_or_default(),
                milestone: task.milestone,
                duration: None,
                scheduled: false,
                unscheduled_reason: None,
                planned_start: None,
                planned_finish: None,
                actual_start: task.actual_start,
                actual_finish: task.actual_finish,
                earliest_start: None,
                earliest_finish: None,
                latest_start: None,
                latest_finish: None,
                total_float: None,
                critical: false,
                authoritative_ready: task.authoritative_ready,
                authoritative_blocked: task.authoritative_blocked,
            },
        );
    }

    // Forward pass in topological order.
    for id in &order {
        let task = &input.tasks[id];
        if unresolved_tasks.contains(id) {
            nodes.get_mut(id).expect("node exists").unscheduled_reason =
                Some(UnscheduledReason::UnresolvedPrerequisite);
            continue;
        }
        let duration = if task.milestone {
            if task.estimate.is_some_and(|estimate| estimate != 0) {
                diagnostics.push(Diagnostic::MalformedDuration {
                    task: id.clone(),
                    detail: "milestone must have zero duration".into(),
                });
                nodes.get_mut(id).expect("node exists").unscheduled_reason =
                    Some(UnscheduledReason::MalformedDuration);
                continue;
            }
            0
        } else {
            match task.estimate {
                None => {
                    diagnostics.push(Diagnostic::MissingEstimate { task: id.clone() });
                    nodes.get_mut(id).expect("node exists").unscheduled_reason =
                        Some(UnscheduledReason::MissingEstimate);
                    continue;
                }
                Some(estimate) if estimate < 0 => {
                    diagnostics.push(Diagnostic::MalformedDuration {
                        task: id.clone(),
                        detail: format!("negative duration {estimate}"),
                    });
                    nodes.get_mut(id).expect("node exists").unscheduled_reason =
                        Some(UnscheduledReason::MalformedDuration);
                    continue;
                }
                Some(0) => {
                    diagnostics.push(Diagnostic::MalformedDuration {
                        task: id.clone(),
                        detail: "non-milestone zero duration; set milestone=true explicitly".into(),
                    });
                    nodes.get_mut(id).expect("node exists").unscheduled_reason =
                        Some(UnscheduledReason::MalformedDuration);
                    continue;
                }
                Some(estimate) => estimate,
            }
        };
        let prerequisites = nodes[id].prerequisites.clone();
        let mut earliest_start = aligned_release.max(task.release.unwrap_or(aligned_release));
        let mut blocked = false;
        for prerequisite in &prerequisites {
            let Some(prereq) = nodes.get(prerequisite) else {
                blocked = true;
                break;
            };
            if !prereq.scheduled {
                blocked = true;
                break;
            }
            if let Some(finish) = prereq.earliest_finish {
                earliest_start = earliest_start.max(finish);
            }
        }
        let node = nodes.get_mut(id).expect("node exists");
        node.duration = Some(duration);
        if blocked {
            node.unscheduled_reason = Some(UnscheduledReason::PrerequisiteUnscheduled);
            continue;
        }
        let earliest_start = input.calendar.align_forward(earliest_start);
        let earliest_finish = input.calendar.add_duration(earliest_start, duration);
        node.scheduled = true;
        node.unscheduled_reason = None;
        node.earliest_start = Some(earliest_start);
        node.earliest_finish = Some(earliest_finish);
        node.planned_start = Some(earliest_start);
        node.planned_finish = Some(earliest_finish);
    }

    // Nodes outside topological order are cycle members or blocked by a cycle.
    for id in &leftover {
        let node = nodes.get_mut(id).expect("node exists");
        node.unscheduled_reason = Some(if cycle_nodes.contains(id) {
            UnscheduledReason::Cycle
        } else {
            UnscheduledReason::CycleBlocked
        });
    }

    let scheduled_ids: Vec<String> = nodes
        .values()
        .filter(|node| node.scheduled)
        .map(|node| node.id.clone())
        .collect();
    let project_finish = scheduled_ids
        .iter()
        .filter_map(|id| nodes[id].earliest_finish)
        .max()
        .unwrap_or(aligned_release);
    let deadline_or_finish = input.deadline.unwrap_or(project_finish);

    // Scheduled-only reverse adjacency for backward pass.
    let mut scheduled_dependents: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for id in &scheduled_ids {
        for prerequisite in &nodes[id].prerequisites {
            if nodes.get(prerequisite).is_some_and(|node| node.scheduled) {
                scheduled_dependents
                    .entry(prerequisite.clone())
                    .or_default()
                    .push(id.clone());
            }
        }
    }
    for children in scheduled_dependents.values_mut() {
        children.sort();
        children.dedup();
    }

    let mut scheduled_order: Vec<String> = order
        .iter()
        .filter(|id| nodes.get(*id).is_some_and(|node| node.scheduled))
        .cloned()
        .collect();
    scheduled_order.reverse();
    let mut latest_finish_map: BTreeMap<String, i64> = BTreeMap::new();
    let mut latest_start_map: BTreeMap<String, i64> = BTreeMap::new();
    for id in &scheduled_order {
        let duration = nodes[id].duration.unwrap_or(0);
        let latest_finish = scheduled_dependents
            .get(id)
            .and_then(|children| {
                children
                    .iter()
                    .filter_map(|child| latest_start_map.get(child))
                    .copied()
                    .min()
            })
            .unwrap_or(deadline_or_finish);
        let latest_start = input.calendar.sub_duration(latest_finish, duration);
        latest_finish_map.insert(id.clone(), latest_finish);
        latest_start_map.insert(id.clone(), latest_start);
        let node = nodes.get_mut(id).expect("node exists");
        node.latest_finish = Some(latest_finish);
        node.latest_start = Some(latest_start);
        node.total_float = node
            .earliest_start
            .map(|earliest| input.calendar.working_difference(earliest, latest_start));
        node.critical = node.total_float == Some(0);
    }

    let mut critical_tasks: Vec<String> = scheduled_ids
        .iter()
        .filter(|id| nodes.get(*id).is_some_and(|node| node.critical))
        .cloned()
        .collect();
    critical_tasks.sort();
    let critical_path = if let Some(end) = scheduled_ids
        .iter()
        .filter(|id| nodes.get(*id).and_then(|node| node.earliest_finish) == Some(project_finish))
        .min()
    {
        let mut path = vec![end.clone()];
        let mut cursor = end.clone();
        while let Some(prerequisite) = nodes[&cursor]
            .prerequisites
            .iter()
            .filter(|prereq| nodes.get(*prereq).is_some_and(|node| node.scheduled))
            .max_by(|a, b| {
                let fa = nodes[*a].earliest_finish.unwrap_or(i64::MIN);
                let fb = nodes[*b].earliest_finish.unwrap_or(i64::MIN);
                fa.cmp(&fb).then_with(|| b.cmp(a))
            })
            .cloned()
        {
            path.push(prerequisite.clone());
            cursor = prerequisite;
        }
        path.reverse();
        path
    } else {
        Vec::new()
    };

    // Epic/parent rollups: min scheduled start / max finish of descendants,
    // never summing overlapping durations and never duplicating shared prereqs.
    let mut children_map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (id, task) in &input.tasks {
        if let Some(parent) = &task.parent
            && ids.contains(parent)
        {
            children_map
                .entry(parent.clone())
                .or_default()
                .push(id.clone());
        }
    }
    for children in children_map.values_mut() {
        children.sort();
    }
    let mut rollups = BTreeMap::new();
    for parent in children_map.keys() {
        let mut stack: Vec<String> = children_map[parent].clone();
        let mut visited = BTreeSet::new();
        let mut start: Option<i64> = None;
        let mut finish: Option<i64> = None;
        let mut scheduled_children = 0usize;
        let mut unscheduled_children = 0usize;
        let mut milestones = 0usize;
        while let Some(child) = stack.pop() {
            if !visited.insert(child.clone()) {
                continue;
            }
            if let Some(node) = nodes.get(&child) {
                if node.scheduled {
                    scheduled_children += 1;
                    if node.milestone {
                        milestones += 1;
                    }
                    if let Some(s) = node.planned_start {
                        start = Some(start.map_or(s, |current| current.min(s)));
                    }
                    if let Some(f) = node.planned_finish {
                        finish = Some(finish.map_or(f, |current| current.max(f)));
                    }
                } else {
                    unscheduled_children += 1;
                }
            }
            if let Some(next) = children_map.get(&child) {
                stack.extend(next.iter().cloned());
            }
        }
        rollups.insert(
            parent.clone(),
            EpicRollup {
                start,
                finish,
                scheduled_children,
                unscheduled_children,
                milestones,
            },
        );
    }

    let unscheduled: Vec<String> = nodes
        .values()
        .filter(|node| !node.scheduled)
        .map(|node| node.id.clone())
        .collect();

    ScheduleOutput {
        schema: SCHEDULE_SCHEMA.into(),
        source: input.source.clone(),
        partial: input.source.partial,
        project_release,
        deadline: input.deadline,
        calendar: input.calendar.clone(),
        timezone: input.timezone.clone(),
        order,
        nodes,
        edges,
        parent_edges,
        rollups,
        critical_path,
        critical_tasks,
        unscheduled,
        diagnostics,
    }
}

/// Filter rows for presentation while retaining boundary prerequisite edges.
pub fn filter_schedule(output: &ScheduleOutput, keep: &BTreeSet<String>) -> FilteredView {
    let nodes: Vec<String> = output
        .nodes
        .keys()
        .filter(|id| keep.contains(*id))
        .cloned()
        .collect();
    let mut edges = Vec::new();
    let mut external = BTreeSet::new();
    for edge in &output.edges {
        if keep.contains(&edge.to) {
            edges.push(edge.clone());
            if !keep.contains(&edge.from) {
                external.insert(edge.from.clone());
            }
        }
    }
    FilteredView {
        nodes,
        edges,
        external_prerequisites: external.into_iter().collect(),
    }
}

fn value_string(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_string)
}

fn value_i64(value: &Value, key: &str) -> Option<i64> {
    value.get(key).and_then(Value::as_i64)
}

fn parse_dependencies(value: &Value) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(items) = value.get("dependencies").and_then(Value::as_array) {
        for item in items {
            if let Some(id) = item.as_str() {
                out.push(id.to_string());
            } else if let Some(id) = item
                .get("depends_on_id")
                .or_else(|| item.get("id"))
                .or_else(|| item.get("task_id"))
                .and_then(Value::as_str)
            {
                out.push(id.to_string());
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Convert a canonical Marbles snapshot (`tasks` array or ID map/tree) into
/// schedule input. Only explicit schedule fields are read; absent durations
/// remain `None` (unscheduled) and are never inferred from title/status/dates.
pub fn from_marbles_snapshot(value: &Value) -> Result<ScheduleInput, String> {
    let mut source = SourceRef::default();
    if let Some(scope) = value.get("scope") {
        source.desktop = value_string(scope, "desktop");
        source.book = value_string(scope, "book");
        source.project = value_string(scope, "project");
    }
    if let Some(partial) = value
        .pointer("/pagination/full_snapshot/complete")
        .and_then(Value::as_bool)
    {
        source.partial = !partial;
    }
    if let Some(partial) = value.get("partial").and_then(Value::as_bool) {
        source.partial = partial;
    }
    if let Some(revision) = value
        .get("revision")
        .or_else(|| value.pointer("/source/revision"))
    {
        source.revision = revision
            .as_str()
            .map(str::to_string)
            .or_else(|| revision.as_i64().map(|n| n.to_string()));
    }
    let mut input = ScheduleInput {
        schema: Some("soil.schedule.marbles-input.v1".into()),
        source,
        project_release: value_i64(value, "project_release").or(Some(0)),
        deadline: value_i64(value, "deadline"),
        calendar: value
            .get("calendar")
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .map_err(|error| format!("invalid calendar: {error}"))?
            .unwrap_or_default(),
        timezone: value_string(value, "timezone").unwrap_or_default(),
        tasks: BTreeMap::new(),
    };
    let entries: Vec<(String, Value)> = if let Some(tasks) = value.get("tasks") {
        if let Some(array) = tasks.as_array() {
            array
                .iter()
                .filter_map(|task| {
                    task.get("id")
                        .and_then(Value::as_str)
                        .map(|id| (id.to_string(), task.clone()))
                })
                .collect()
        } else if let Some(object) = tasks.as_object() {
            object
                .iter()
                .map(|(id, task)| (id.clone(), task.clone()))
                .collect()
        } else {
            return Err("tasks must be an array or ID map".into());
        }
    } else if let Some(array) = value.as_array() {
        array
            .iter()
            .filter_map(|task| {
                task.get("id")
                    .and_then(Value::as_str)
                    .map(|id| (id.to_string(), task.clone()))
            })
            .collect()
    } else if let Some(object) = value.as_object() {
        object
            .iter()
            .map(|(id, task)| (id.clone(), task.clone()))
            .collect()
    } else {
        return Err("snapshot must contain tasks array/map or be an array/map".into());
    };
    for (id, task) in entries {
        let metadata = task.get("metadata");
        let schedule = metadata.and_then(|m| m.get("schedule"));
        let estimate = value_i64(&task, "estimate")
            .or_else(|| value_i64(&task, "estimate_days"))
            .or_else(|| schedule.and_then(|s| value_i64(s, "estimate_days")))
            .or_else(|| schedule.and_then(|s| value_i64(s, "estimate")))
            .or_else(|| metadata.and_then(|m| value_i64(m, "estimate_days")));
        let milestone = task
            .get("milestone")
            .and_then(Value::as_bool)
            .or_else(|| {
                schedule
                    .and_then(|s| s.get("milestone"))
                    .and_then(Value::as_bool)
            })
            .unwrap_or(false);
        let release = value_i64(&task, "release")
            .or_else(|| value_i64(&task, "earliest_start"))
            .or_else(|| schedule.and_then(|s| value_i64(s, "release")))
            .or_else(|| schedule.and_then(|s| value_i64(s, "earliest_start")));
        let actual_start = value_i64(&task, "actual_start")
            .or_else(|| schedule.and_then(|s| value_i64(s, "actual_start")));
        let actual_finish = value_i64(&task, "actual_finish")
            .or_else(|| schedule.and_then(|s| value_i64(s, "actual_finish")));
        let revision = task.get("revision").and_then(|r| {
            r.as_str()
                .map(str::to_string)
                .or_else(|| r.as_i64().map(|n| n.to_string()))
        });
        let evidence = task
            .get("evidence")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| match item {
                        Value::String(s) => Some(s.clone()),
                        Value::Object(map) => map
                            .get("id")
                            .or_else(|| map.get("cid"))
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default();
        input.tasks.insert(
            id,
            TaskInput {
                title: value_string(&task, "title"),
                status: value_string(&task, "status"),
                owner: value_string(&task, "assignee").or_else(|| value_string(&task, "owner")),
                project: value_string(&task, "project"),
                parent: value_string(&task, "parent"),
                prerequisites: parse_dependencies(&task),
                estimate,
                milestone,
                release,
                actual_start,
                actual_finish,
                revision,
                evidence,
                authoritative_ready: task.get("ready").and_then(Value::as_bool),
                authoritative_blocked: task.get("blocked").and_then(Value::as_bool),
            },
        );
    }
    Ok(input)
}

fn status_state(status: Option<&str>, critical: bool) -> &'static str {
    if critical {
        return "warning";
    }
    match status {
        Some("closed") | Some("superseded") => "good",
        Some("in_progress") | Some("review") => "warning",
        Some("blocked") => "critical",
        _ => "neutral",
    }
}

fn widget_data(output: &ScheduleOutput, state: &str, detail: String, provenance: &str) -> Value {
    let source = output
        .source
        .book
        .clone()
        .or_else(|| output.source.desktop.clone())
        .unwrap_or_else(|| "marbles".into());
    json!({
        "state": state,
        "source": source,
        "detail": detail,
        "provenance": provenance,
    })
}

fn short_title(node: &ScheduledNode) -> String {
    let title = node.title.clone().unwrap_or_else(|| node.id.clone());
    if title.chars().count() <= 48 {
        title
    } else {
        format!("{}…", title.chars().take(47).collect::<String>())
    }
}

/// Build an existing Mu `span_timeline` Gantt spec. Planned and actual ranges
/// are separate spans; unknown durations are never assigned fabricated dates.
pub fn to_mu_gantt(output: &ScheduleOutput, id: &str, title: &str, provenance: &str) -> Value {
    let mut spans = Vec::new();
    for node in output.nodes.values() {
        let lane = format!("{} · {}", node.id, short_title(node));
        if let (Some(start), Some(finish)) = (node.actual_start, node.actual_finish) {
            spans.push(json!({
                "id": format!("{}:actual", node.id),
                "label": format!("{} · actual", short_title(node)),
                "lane": lane,
                "start": start,
                "end": finish,
                "state": "good",
                "detail": format!("actual · {} · {}", node.id, node.status.as_deref().unwrap_or("status/unknown")),
            }));
        }
        if let (Some(start), Some(finish)) = (node.planned_start, node.planned_finish) {
            let critical = output.critical_path.contains(&node.id) || node.critical;
            let mut detail = format!(
                "planned/estimated · {} · status={} · float={}",
                node.id,
                node.status.as_deref().unwrap_or("unknown"),
                node.total_float
                    .map_or_else(|| "n/a".into(), |f| f.to_string())
            );
            if node.milestone {
                detail.push_str(" · milestone");
            }
            if critical {
                detail.push_str(" · critical-path");
            }
            spans.push(json!({
                "id": format!("{}:planned", node.id),
                "label": short_title(node),
                "lane": lane,
                "start": start,
                "end": finish,
                "state": status_state(node.status.as_deref(), critical),
                "detail": detail,
            }));
        }
    }
    let state = if output.partial {
        "partial"
    } else if spans.is_empty() {
        "no_data"
    } else if output.diagnostics.iter().any(|d| {
        matches!(
            d,
            Diagnostic::Cycle { .. } | Diagnostic::UnresolvedPrerequisite { .. }
        )
    }) {
        "partial"
    } else {
        "ready"
    };
    let detail = format!(
        "{} scheduled · {} unscheduled · {} dependency edges · {} diagnostics · critical path {}",
        output.nodes.values().filter(|n| n.scheduled).count(),
        output.unscheduled.len(),
        output.edges.len(),
        output.diagnostics.len(),
        output.critical_path.join(" → ")
    );
    json!({
        "schema_version": 2,
        "id": id,
        "kind": "span_timeline",
        "title": title,
        "style": "gantt",
        "unit": "days",
        "spans": spans,
        "data": widget_data(output, state, detail, provenance),
    })
}

/// Existing Mu status-list projection for unknown/unscheduled rows. This is
/// how a live snapshot with no canonical estimates stays visibly unscheduled
/// instead of inventing dates for a Gantt bar.
pub fn to_mu_unscheduled(
    output: &ScheduleOutput,
    id: &str,
    title: &str,
    provenance: &str,
) -> Value {
    let nodes: Vec<Value> = output
        .nodes
        .values()
        .filter(|node| !node.scheduled)
        .take(24)
        .map(|node| {
            let reason = node
                .unscheduled_reason
                .as_ref()
                .map(|value| serde_json::to_string(value).unwrap_or_else(|_| "unscheduled".into()))
                .unwrap_or_else(|| "unscheduled".into());
            json!({
                "label": format!("{} · {}", node.id, short_title(node)),
                "state": "neutral",
                "detail": format!("{} · {}", node.status.as_deref().unwrap_or("unknown"), reason),
            })
        })
        .collect();
    let total = output.unscheduled.len();
    let state = if output.partial {
        "partial"
    } else if total == 0 {
        "no_data"
    } else {
        "ready"
    };
    json!({
        "schema_version": 2,
        "id": id,
        "kind": "status_list",
        "title": title,
        "nodes": nodes,
        "data": widget_data(output, state, format!("{total} unscheduled records; showing first {}", nodes.len()), provenance),
    })
}

/// Build an existing Mu `dag_graph` spec from prerequisite edges only.
/// Parent membership stays in `parent_edges` and is never fabricated as a
/// prerequisite edge. Cycles are an error rather than silently removed.
pub fn to_mu_dag(
    output: &ScheduleOutput,
    id: &str,
    title: &str,
    provenance: &str,
) -> Result<Value, String> {
    if output
        .diagnostics
        .iter()
        .any(|d| matches!(d, Diagnostic::Cycle { .. }))
    {
        return Err("cannot render DAG widget with a dependency cycle; inspect diagnostics".into());
    }
    if output.nodes.len() > 512 {
        return Err(format!(
            "DAG widget supports at most 512 nodes; scope to one project (got {})",
            output.nodes.len()
        ));
    }
    if output.edges.len() > 2048 {
        return Err(format!(
            "DAG widget supports at most 2048 edges; scope to one project (got {})",
            output.edges.len()
        ));
    }
    let nodes: Vec<Value> = output
        .nodes
        .values()
        .map(|node| {
            let critical = output.critical_path.contains(&node.id) || node.critical;
            json!({
                "id": node.id,
                "label": short_title(node),
                "detail": format!(
                    "{} · {} · planned={}..{} · actual={}..{}",
                    node.status.as_deref().unwrap_or("unknown"),
                    node.unscheduled_reason.as_ref().map_or_else(|| "scheduled".into(), |r| serde_json::to_string(r).unwrap_or_else(|_| "unscheduled".into())),
                    node.planned_start.map_or_else(|| "?".into(), |v| v.to_string()),
                    node.planned_finish.map_or_else(|| "?".into(), |v| v.to_string()),
                    node.actual_start.map_or_else(|| "?".into(), |v| v.to_string()),
                    node.actual_finish.map_or_else(|| "?".into(), |v| v.to_string()),
                ),
                "group": node.parent.clone().or_else(|| node.owner.clone()),
                "heat": if critical { 1.0 } else if node.scheduled { 0.6 } else { 0.2 },
                "state": status_state(node.status.as_deref(), critical),
            })
        })
        .collect();
    let edges: Vec<Value> = output
        .edges
        .iter()
        .filter(|edge| output.nodes.contains_key(&edge.from) && output.nodes.contains_key(&edge.to))
        .map(|edge| {
            let critical = output
                .critical_path
                .windows(2)
                .any(|pair| pair[0] == edge.from && pair[1] == edge.to);
            json!({
                "from": edge.from,
                "to": edge.to,
                "heat": if critical { 1.0 } else { 0.5 },
                "activity": if critical { 0.8 } else { 0.0 },
            })
        })
        .collect();
    let state = if output.partial {
        "partial"
    } else if nodes.is_empty() {
        "no_data"
    } else {
        "ready"
    };
    let detail = format!(
        "{} nodes · {} prerequisite edges · parent membership separate · {}",
        nodes.len(),
        edges.len(),
        if output.critical_path.is_empty() {
            "no critical path".into()
        } else {
            format!("critical path {}", output.critical_path.join(" → "))
        }
    );
    Ok(json!({
        "schema_version": 2,
        "id": id,
        "kind": "dag_graph",
        "title": title,
        "nodes": nodes,
        "edges": edges,
        "data": widget_data(output, state, detail, provenance),
    }))
}

#[cfg(test)]
mod tests;
