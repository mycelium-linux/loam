//! Thin file-to-file projection for soil-schedule. No network, daemon, store
//! or registry: callers supply a canonical snapshot or schedule input file and
//! receive schedule diagnostics plus existing Mu widget JSON.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::{Value, json};
use soil_schedule::{
    Calendar, ScheduleInput, SourceRef, TaskInput, from_marbles_snapshot, schedule, to_mu_dag,
    to_mu_gantt, to_mu_unscheduled,
};

fn acceptance_fixture() -> ScheduleInput {
    let mut tasks = BTreeMap::new();
    tasks.insert(
        "A".into(),
        TaskInput {
            title: Some("A · 2d".into()),
            estimate: Some(2),
            ..Default::default()
        },
    );
    tasks.insert(
        "B".into(),
        TaskInput {
            title: Some("B · 3d".into()),
            estimate: Some(3),
            prerequisites: vec!["A".into()],
            ..Default::default()
        },
    );
    tasks.insert(
        "C".into(),
        TaskInput {
            title: Some("C · 4d".into()),
            estimate: Some(4),
            prerequisites: vec!["A".into()],
            ..Default::default()
        },
    );
    tasks.insert(
        "D".into(),
        TaskInput {
            title: Some("D · 1d".into()),
            estimate: Some(1),
            prerequisites: vec!["B".into(), "C".into()],
            ..Default::default()
        },
    );
    ScheduleInput {
        schema: Some("soil.schedule.fixture.v1".into()),
        source: SourceRef {
            desktop: Some("fpl".into()),
            book: Some("fixture/redux-acceptance".into()),
            project: Some("acceptance".into()),
            partial: false,
            note: None,
            revision: Some("1".into()),
        },
        project_release: Some(0),
        deadline: None,
        calendar: Calendar::default(),
        timezone: "UTC".into(),
        tasks,
    }
}

fn main() {
    if let Err(error) = run() {
        eprintln!("soil-schedule: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut input_path: Option<PathBuf> = None;
    let mut out_dir: Option<PathBuf> = None;
    let mut format = "auto".to_string();
    let mut project: Option<String> = None;
    let mut provenance = "live".to_string();
    let mut fixture: Option<String> = None;
    let mut gantt_id = "redux-gantt".to_string();
    let mut dag_id = "redux-dag".to_string();
    let mut title = "Redux DAG → Gantt".to_string();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--input" => {
                i += 1;
                input_path = Some(args.get(i).ok_or("--input PATH")?.into());
            }
            "--out-dir" => {
                i += 1;
                out_dir = Some(args.get(i).ok_or("--out-dir DIR")?.into());
            }
            "--format" => {
                i += 1;
                format = args.get(i).ok_or("--format VALUE")?.clone();
            }
            "--project" => {
                i += 1;
                project = Some(args.get(i).ok_or("--project ID")?.clone());
            }
            "--provenance" => {
                i += 1;
                provenance = args.get(i).ok_or("--provenance VALUE")?.clone();
            }
            "--fixture" => {
                i += 1;
                fixture = Some(args.get(i).ok_or("--fixture NAME")?.clone());
            }
            "--gantt-id" => {
                i += 1;
                gantt_id = args.get(i).ok_or("--gantt-id ID")?.clone();
            }
            "--dag-id" => {
                i += 1;
                dag_id = args.get(i).ok_or("--dag-id ID")?.clone();
            }
            "--title" => {
                i += 1;
                title = args.get(i).ok_or("--title TEXT")?.clone();
            }
            "--help" | "-h" => {
                println!(
                    "usage: soil-schedule (--fixture acceptance | --input FILE [--format auto|marbles|schedule]) --out-dir DIR [--project ID] [--provenance live|sample] [--gantt-id ID] [--dag-id ID] [--title TEXT]"
                );
                return Ok(());
            }
            other => return Err(format!("unknown option {other}")),
        }
        i += 1;
    }
    let out_dir = out_dir.ok_or("--out-dir DIR is required")?;
    std::fs::create_dir_all(&out_dir).map_err(|error| error.to_string())?;
    let mut input = if let Some(name) = fixture {
        match name.as_str() {
            "acceptance" => acceptance_fixture(),
            other => return Err(format!("unknown fixture {other}")),
        }
    } else {
        let path = input_path.ok_or("--input FILE or --fixture acceptance is required")?;
        let bytes =
            std::fs::read(&path).map_err(|error| format!("read {}: {error}", path.display()))?;
        let value: Value =
            serde_json::from_slice(&bytes).map_err(|error| format!("parse JSON: {error}"))?;
        let is_marbles = match format.as_str() {
            "marbles" => true,
            "schedule" => false,
            "auto" => {
                value.get("tasks").is_some_and(|tasks| tasks.is_array())
                    || value.get("scope").is_some()
                    || value
                        .get("schema")
                        .and_then(Value::as_str)
                        .is_some_and(|s| s.starts_with("fpl.marbles"))
            }
            other => return Err(format!("unknown format {other}")),
        };
        if is_marbles {
            from_marbles_snapshot(&value)?
        } else {
            serde_json::from_value(value)
                .map_err(|error| format!("parse schedule input: {error}"))?
        }
    };
    if let Some(project) = project {
        input
            .tasks
            .retain(|_, task| task.project.as_deref() == Some(project.as_str()));
        input.source.project = Some(project);
        input.source.partial = true;
        input.source.note =
            Some("filtered to one project; out-of-scope prerequisites remain unresolved".into());
    }
    let output = schedule(&input);
    let gantt = to_mu_gantt(&output, &gantt_id, &title, &provenance);
    let unscheduled = to_mu_unscheduled(
        &output,
        &format!("{gantt_id}-unscheduled"),
        &format!("{title} · unscheduled"),
        &provenance,
    );
    let dag = match to_mu_dag(&output, &dag_id, &title, &provenance) {
        Ok(dag) => Some(dag),
        Err(error) => {
            std::fs::write(
                out_dir.join("dag-error.json"),
                json!({"error": error}).to_string(),
            )
            .map_err(|e| e.to_string())?;
            None
        }
    };
    std::fs::write(
        out_dir.join("schedule.json"),
        serde_json::to_vec_pretty(&output).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    std::fs::write(
        out_dir.join("unscheduled.json"),
        serde_json::to_vec_pretty(&unscheduled).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    if gantt["spans"]
        .as_array()
        .is_some_and(|spans| !spans.is_empty())
    {
        std::fs::write(
            out_dir.join("gantt.json"),
            serde_json::to_vec_pretty(&gantt).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
    } else {
        std::fs::write(
            out_dir.join("gantt-empty.json"),
            serde_json::to_vec_pretty(&gantt).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
    }
    if let Some(dag) = dag {
        std::fs::write(
            out_dir.join("dag.json"),
            serde_json::to_vec_pretty(&dag).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
    }
    println!(
        "scheduled={} unscheduled={} edges={} diagnostics={} critical_path={}",
        output.nodes.values().filter(|node| node.scheduled).count(),
        output.unscheduled.len(),
        output.edges.len(),
        output.diagnostics.len(),
        output.critical_path.join("->")
    );
    Ok(())
}
