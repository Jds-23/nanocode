use std::{
    ops::Range,
    process::ExitCode,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use nanocode_code_mode::ToolContext;
use nanocode_sync::block_on;
use nanocode_tool_host::{
    ToolInput, ToolOutput, Tools,
    plan::PlanScope,
    runtime::ToolRuntime,
    sim::{self as host_sim, Mutation as Rule},
};
use serde_json::{Value, json};

use crate::{
    executor::Clock,
    rng::{FNV_OFFSET, Rng, fnv},
};

const MAIN: &str = "plan-main";
const SUBAGENT: &str = "plan-subagent";
const PLAN_FILE: &str = "/home/plans/plan-gate.md";
const OTHER_FILE: &str = "src/lib.rs";
const READ: &str = "Read";
const WRITE: &str = "Write";
const BASH: &str = "Bash";
const DEPLOY: &str = "deploy";
const TOOLS: [&str; 4] = [READ, WRITE, BASH, DEPLOY];
const READ_ONLY_COMMANDS: [&str; 5] = [
    "ls -la",
    "cat README.md",
    "grep -rn TODO src",
    "head -5 Cargo.toml",
    "wc -l src/main.rs",
];
const MUTATING_COMMANDS: [&str; 5] = [
    "rm -rf target",
    "touch new.txt",
    "echo hi > out.txt",
    "mkdir build",
    "cp a.txt b.txt",
];
const REFUSED: &str = "Plan mode is on";
const CALLS: Range<u64> = 20..200;
const TOGGLE_ONE_IN: u64 = 6;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlanGateMutation {
    None,
    NestedOpen,
}

impl PlanGateMutation {
    const ALL: [Self; 2] = [Self::None, Self::NestedOpen];

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|mutation| mutation.name() == name)
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::NestedOpen => "nested_open",
        }
    }

    pub fn names() -> String {
        Self::ALL[1..]
            .iter()
            .map(|mutation| mutation.name())
            .collect::<Vec<_>>()
            .join("|")
    }

    const fn rule(self) -> Rule {
        match self {
            Self::None => Rule::None,
            Self::NestedOpen => Rule::PlanNestedOpen,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct PlanGateStats {
    pub seeds: u64,
    pub calls: u64,
    pub nested: u64,
    pub planning: u64,
    pub refused: u64,
    pub read_only: u64,
    pub subagent: u64,
    pub toggles: u64,
}

impl PlanGateStats {
    pub const fn add(&mut self, other: &Self) {
        self.seeds += other.seeds;
        self.calls += other.calls;
        self.nested += other.nested;
        self.planning += other.planning;
        self.refused += other.refused;
        self.read_only += other.read_only;
        self.subagent += other.subagent;
        self.toggles += other.toggles;
    }
}

struct Outcome {
    digest: u64,
    wrong: Option<String>,
    stats: PlanGateStats,
    shape: String,
}

struct Ran(Arc<AtomicU64>);

impl nanocode::FunctionHandler for Ran {
    fn call<'a>(
        &'a self,
        _name: &'a str,
        _input: Value,
        _context: nanocode::tools::ToolContext<'a>,
    ) -> nanocode::HostFuture<'a, Result<Value, String>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move { Ok(json!({ "ok": true })) })
    }
}

struct Call {
    tool: &'static str,
    input: Value,
    read_only: bool,
}

fn tools(ran: &Arc<AtomicU64>) -> Tools {
    let schema = json!({ "type": "object" });
    TOOLS
        .iter()
        .fold(Tools::builder().without_defaults(), |builder, name| {
            builder.tool(nanocode::FunctionTool::new(
                *name,
                "A plan gate tool",
                schema.clone(),
                Arc::new(Ran(Arc::clone(ran))),
            ))
        })
        .build()
        .expect("the plan_gate tools build")
}

fn call(rng: &mut Rng) -> Call {
    match rng.below(4) {
        0 => Call {
            tool: READ,
            input: json!({ "file_path": OTHER_FILE }),
            read_only: true,
        },
        1 => {
            let plan_file = rng.below(2) == 0;
            Call {
                tool: WRITE,
                input: json!({
                    "file_path": if plan_file { PLAN_FILE } else { OTHER_FILE },
                    "content": "plan",
                }),
                read_only: plan_file,
            }
        }
        2 => {
            let read_only = rng.below(2) == 0;
            let commands = if read_only {
                READ_ONLY_COMMANDS
            } else {
                MUTATING_COMMANDS
            };
            Call {
                tool: BASH,
                input: json!({ "command": commands[rng.pick(commands.len())] }),
                read_only,
            }
        }
        _ => Call {
            tool: DEPLOY,
            input: json!({ "target": "production" }),
            read_only: false,
        },
    }
}

fn execute(
    runtime: &ToolRuntime,
    session: &str,
    step: &str,
    call: &Call,
    nested: bool,
) -> ToolOutput {
    let context = ToolContext::new("", session, step, &[], usize::MAX);
    if nested {
        return block_on(runtime.execute_nested_tool(call.tool, call.input.clone(), context));
    }
    let raw = serde_json::value::to_raw_value(&call.input).expect("the call input serializes");
    block_on(runtime.execute_tool(call.tool, ToolInput::Function(raw), context))
        .unwrap_or_else(|error| ToolOutput::error(error.to_string()))
}

fn said(output: &ToolOutput) -> String {
    match &output.output {
        nanocode_tool_host::contract::ToolOutputBody::Text(text) => text.clone(),
        body => body.structured_result().to_string(),
    }
}

fn run_seed(seed: u64, mutation: PlanGateMutation) -> Outcome {
    host_sim::mutate(mutation.rule());
    crate::host::enter(seed, &Clock::new());
    let mut rng = Rng::derive(seed, "plan_gate");
    let calls = rng.range(CALLS.start, CALLS.end);
    let shape = format!("calls={calls}");
    let ran = Arc::new(AtomicU64::new(0));
    let tools = tools(&ran);
    let gate = tools.plan_gate();
    let runtime = ToolRuntime::new_with_tools(std::env::temp_dir(), Vec::new(), &tools);
    assert!(
        Arc::ptr_eq(&gate, &runtime.plan_gate()),
        "the runtime checks the gate its tools carry"
    );
    let mut stats = PlanGateStats {
        seeds: 1,
        calls,
        ..PlanGateStats::default()
    };
    let mut digest = fnv(FNV_OFFSET, shape.as_bytes());
    let mut wrong = None;
    let mut planning = false;
    for index in 0..calls {
        if rng.below(TOGGLE_ONE_IN) == 0 {
            planning = !planning;
            stats.toggles += 1;
            if planning {
                gate.enter(MAIN, PlanScope::with_plan_file(PLAN_FILE));
            } else {
                drop(gate.leave(MAIN));
            }
        }
        let session = if rng.below(4) == 0 { SUBAGENT } else { MAIN };
        let nested = rng.below(2) == 0;
        let call = call(&mut rng);
        let gated = session == MAIN && planning;
        let expected = !gated || call.read_only;
        let step = format!("step-{index}");
        let before = ran.load(Ordering::SeqCst);
        let output = execute(&runtime, session, &step, &call, nested);
        let executed = ran.load(Ordering::SeqCst) != before;
        stats.nested += u64::from(nested);
        stats.planning += u64::from(gated);
        stats.subagent += u64::from(session == SUBAGENT);
        stats.read_only += u64::from(gated && call.read_only);
        stats.refused += u64::from(!expected);
        digest = fnv(
            digest,
            format!(
                "{step}:{session}:{}:{nested}:{executed}:{}",
                call.tool, output.success
            )
            .as_bytes(),
        );
        if executed != expected {
            wrong = Some(format!(
                "plan_gate: call {index} {} {} in {session} (planning={planning}, nested={nested}) ran={executed}, expected {expected}",
                call.tool, call.input
            ));
            break;
        }
        if !expected && (output.success || !said(&output).contains(REFUSED)) {
            wrong = Some(format!(
                "plan_gate: refused call {index} {} did not report plan mode: {:?}",
                call.tool,
                said(&output)
            ));
            break;
        }
    }
    host_sim::mutate(Rule::None);
    Outcome {
        digest,
        wrong,
        stats,
        shape,
    }
}

pub fn judge(
    seed: u64,
    mutation: PlanGateMutation,
    twice: bool,
    verbose: bool,
    totals: &mut PlanGateStats,
) -> Option<String> {
    let first = run_seed(seed, mutation);
    totals.add(&first.stats);
    if verbose {
        println!(
            "seed {seed} digest {:016x} {} stats={:?}",
            first.digest, first.shape, first.stats
        );
    }
    if first.wrong.is_some() || !twice {
        return first
            .wrong
            .map(|message| format!("{} :: {message}", first.shape));
    }
    let second = run_seed(seed, mutation);
    (second.digest != first.digest || second.wrong.is_some()).then(|| {
        format!(
            "{} :: nondeterminism: digest {:016x} then {:016x}",
            first.shape, first.digest, second.digest
        )
    })
}

pub fn replay(seed: u64, mutation: PlanGateMutation) -> String {
    let mut command = format!("nanocode-sim --scenario plan_gate --seed {seed}");
    if mutation != PlanGateMutation::None {
        command.push_str(" --mutation ");
        command.push_str(mutation.name());
    }
    command
}

pub fn report(
    seeds: &Range<u64>,
    passed: u64,
    failed: u64,
    twice: bool,
    mutation: PlanGateMutation,
    totals: &PlanGateStats,
) -> ExitCode {
    println!(
        "RESULT seeds={}..{} scenario=plan_gate mutation={} passed={passed} failed={failed} twice={twice} stats={totals:?}",
        seeds.start,
        seeds.end,
        mutation.name()
    );
    match mutation {
        PlanGateMutation::None if failed == 0 => ExitCode::SUCCESS,
        PlanGateMutation::None => ExitCode::FAILURE,
        _ if failed > 0 => {
            println!("MUTATION {} caught by {failed} seeds", mutation.name());
            ExitCode::SUCCESS
        }
        _ => {
            println!("MUTATION {} NOT caught", mutation.name());
            ExitCode::FAILURE
        }
    }
}
