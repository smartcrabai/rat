//! Model-based tests: replays traces of `spec/scheduler.qnt` against [`rat::store::Store`].
//!
//! Every step of a trace calls the store function that the daemon or CLI uses, and the persisted
//! jobs and runs are then compared with the state of the specification. Run with `npm run mbt`,
//! which puts the pinned Quint on `PATH`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use chrono::{DateTime, Duration, TimeZone, Utc};
use quint_connect::{Driver, Result, State, Step, quint_run, switch};
use rat::model::{Job, JobState, NewJob, Run, RunCompletion, RunStatus};
use rat::schedule::{Schedule, parse_recurring};
use rat::store::Store;
use serde::Deserialize;
use tempfile::TempDir;

const OCCURRENCES: [&str; 5] = ["once0", "once1", "repeat0", "repeat1", "repeat2"];

/// The part of the specification state that the store persists.
#[derive(Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct SpecState {
    job_state: BTreeMap<String, String>,
    next_at: BTreeMap<String, String>,
    once_at: String,
    run_status: BTreeMap<String, String>,
    reservation_count: BTreeMap<String, usize>,
}

#[derive(Default)]
struct StoreDriver {
    world: Option<World>,
}

struct World {
    store: Store,
    now: i64,
    once: i64,
    repeat: i64,
    // Removes the database after `store` is dropped.
    _root: TempDir,
}

/// Maps a tick of the specification to a wall-clock instant.
fn instant(tick: i64) -> Result<DateTime<Utc>> {
    Utc.with_ymd_and_hms(2030, 1, 1, 0, 0, 0)
        .single()
        .map(|base| base + Duration::minutes(tick))
        .ok_or_else(|| anyhow::anyhow!("invalid base instant"))
}

fn scheduled_tick(occurrence: &str) -> Result<i64> {
    match occurrence {
        "once0" | "repeat0" => Ok(1),
        "once1" | "repeat1" => Ok(2),
        "repeat2" => Ok(3),
        _ => anyhow::bail!("unknown occurrence {occurrence}"),
    }
}

/// Names an instant as the specification does. Instants beyond its horizon are `done`.
fn occurrence_name(job: &str, at: Option<DateTime<Utc>>) -> Result<String> {
    let Some(at) = at else {
        return Ok("done".to_owned());
    };
    for occurrence in OCCURRENCES {
        if occurrence.starts_with(job) && instant(scheduled_tick(occurrence)?)? == at {
            return Ok(occurrence.to_owned());
        }
    }
    anyhow::ensure!(
        job == "repeat" && at > instant(3)?,
        "unexpected instant {at}"
    );
    Ok("done".to_owned())
}

fn definition(schedule: Schedule) -> NewJob {
    NewJob {
        command: "true".to_owned(),
        cwd: PathBuf::from("/"),
        path: String::new(),
        env: BTreeMap::new(),
        schedule,
    }
}

fn one_off(occurrence: &str) -> Result<NewJob> {
    Ok(definition(Schedule::OneOff {
        at: instant(scheduled_tick(occurrence)?)?,
        timezone: "UTC".to_owned(),
    }))
}

fn every_minute() -> Result<NewJob> {
    Ok(definition(parse_recurring("* * * * *", "UTC")?))
}

fn completion(status: RunStatus) -> RunCompletion {
    RunCompletion {
        status,
        exit_code: None,
        stdout_bytes: 0,
        stderr_bytes: 0,
        truncated: false,
        output_missing: false,
        message: None,
    }
}

impl World {
    fn new() -> Result<Self> {
        let root = tempfile::tempdir()?;
        let mut store = Store::open(root.path())?;
        let once = store.add(one_off("once0")?, instant(0)?)?.id;
        let repeat = store.add(every_minute()?, instant(0)?)?.id;
        Ok(Self {
            store,
            now: 0,
            once,
            repeat,
            _root: root,
        })
    }

    fn now(&self) -> Result<DateTime<Utc>> {
        instant(self.now)
    }

    fn job_id(&self, job: &str) -> Result<i64> {
        match job {
            "once" => Ok(self.once),
            "repeat" => Ok(self.repeat),
            _ => anyhow::bail!("unknown job {job}"),
        }
    }

    fn job(&self, job: &str) -> Result<Job> {
        self.store.get(self.job_id(job)?)
    }

    fn runs(&self, occurrence: &str) -> Result<Vec<Run>> {
        let job = occurrence.trim_end_matches(|c: char| c.is_ascii_digit());
        let at = instant(scheduled_tick(occurrence)?)?;
        let mut runs = self.store.history(Some(self.job_id(job)?))?;
        runs.retain(|run| run.scheduled_at == at);
        Ok(runs)
    }

    fn run_id(&self, occurrence: &str) -> Result<i64> {
        self.runs(occurrence)?
            .first()
            .map(|run| run.id)
            .ok_or_else(|| anyhow::anyhow!("{occurrence} has no run"))
    }

    /// Reserves the due occurrence of a job the way `Scheduler::dispatch_tick` does.
    fn reserve(&mut self, job: &str) -> Result<Option<Run>> {
        let (id, now) = (self.job_id(job)?, self.now()?);
        let due = self.store.due(now)?.into_iter().find(|due| due.id == id);
        let at = due
            .and_then(|due| due.next_at)
            .ok_or_else(|| anyhow::anyhow!("{job} is not due"))?;
        self.store.reserve(id, at, now)
    }

    /// Returns whether the shell was launched.
    fn launch(&mut self, occurrence: &str) -> Result<bool> {
        let (id, now) = (self.run_id(occurrence)?, self.now()?);
        let launched = self.store.launch_reserved(id, now, || Ok(()))?;
        Ok(launched.is_some())
    }

    fn finish(&mut self, occurrence: &str, status: RunStatus) -> Result<()> {
        let (id, now) = (self.run_id(occurrence)?, self.now()?);
        self.store.finish(id, completion(status), now)
    }

    fn edit(&mut self, job: &str, one_off_at: &str) -> Result<()> {
        let (id, now) = (self.job_id(job)?, self.now()?);
        let definition = match job {
            "once" => one_off(one_off_at)?,
            _ => every_minute()?,
        };
        self.store.edit(id, definition, now).map(|_| ())
    }
}

impl StoreDriver {
    fn world(&mut self) -> Result<&mut World> {
        self.world
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("the trace did not start with init"))
    }
}

impl Driver for StoreDriver {
    type State = SpecState;

    fn step(&mut self, step: &Step) -> Result {
        switch!(step {
            init => self.world = Some(World::new()?),
            advanceTime => self.world()?.now += 1,
            clockStepsBack => self.world()?.now -= 1,
            reserve(job: String) => {
                let run = self.world()?.reserve(&job)?;
                anyhow::ensure!(run.is_some(), "a due occurrence was not reserved");
            },
            passConsumed(job: String) => {
                let run = self.world()?.reserve(&job)?;
                anyhow::ensure!(run.is_none(), "a consumed occurrence was reserved again");
            },
            skipMissed => {
                let world = self.world()?;
                let now = world.now()?;
                world.store.skip_missed(now)?;
            },
            markRunning(occurrence: String) => {
                anyhow::ensure!(self.world()?.launch(&occurrence)?, "the run was not launched");
            },
            dropDeletedReservation(occurrence: String) => {
                anyhow::ensure!(!self.world()?.launch(&occurrence)?, "a deleted job was launched");
            },
            finish(occurrence: String, failed: bool) => {
                let status = if failed { RunStatus::Failed } else { RunStatus::Succeeded };
                self.world()?.finish(&occurrence, status)?;
            },
            finishUncertain(occurrence: String) => {
                self.world()?.finish(&occurrence, RunStatus::Uncertain)?;
            },
            edit(job: String, instant: String) => self.world()?.edit(&job, &instant)?,
            pause(job: String) => {
                let world = self.world()?;
                let id = world.job_id(&job)?;
                world.store.pause(id)?;
            },
            resume(job: String, confirmed: bool) => {
                let world = self.world()?;
                let (id, now) = (world.job_id(&job)?, world.now()?);
                world.store.resume(id, now, confirmed)?;
            },
            overdueResumeIsRefused => {
                let world = self.world()?;
                let (id, now) = (world.once, world.now()?);
                let refused = world.store.resume(id, now, false).is_err();
                anyhow::ensure!(refused, "an overdue one-off resumed without confirmation");
            },
            recover => {
                let world = self.world()?;
                let now = world.now()?;
                world.store.recover(now)?;
                world.store.skip_missed(now)?;
            },
            resolve(job: String) => {
                let world = self.world()?;
                let (id, now) = (world.job_id(&job)?, world.now()?);
                world.store.resolve(id, now)?;
            },
            delete(job: String) => {
                let world = self.world()?;
                let id = world.job_id(&job)?;
                world.store.delete(id)?;
            },
        })
    }
}

fn job_state_name(state: JobState) -> String {
    format!("{state:?}")
}

impl State<StoreDriver> for SpecState {
    fn from_driver(driver: &StoreDriver) -> Result<Self> {
        let world = driver
            .world
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("the trace did not start with init"))?;
        let mut state = Self {
            job_state: BTreeMap::new(),
            next_at: BTreeMap::new(),
            once_at: String::new(),
            run_status: BTreeMap::new(),
            reservation_count: BTreeMap::new(),
        };
        for name in ["once", "repeat"] {
            let job = world.job(name)?;
            if let Schedule::OneOff { at, .. } = &job.definition.schedule {
                state.once_at = occurrence_name(name, Some(*at))?;
            }
            state
                .job_state
                .insert(name.to_owned(), job_state_name(job.state));
            state
                .next_at
                .insert(name.to_owned(), occurrence_name(name, job.next_at)?);
        }
        let mut known = BTreeSet::new();
        for occurrence in OCCURRENCES {
            let runs = world.runs(occurrence)?;
            known.extend(runs.iter().map(|run| run.id));
            let status = runs
                .first()
                .map_or_else(|| "Absent".to_owned(), |run| format!("{:?}", run.status));
            state.run_status.insert(occurrence.to_owned(), status);
            state
                .reservation_count
                .insert(occurrence.to_owned(), runs.len());
        }
        let total = world.store.history(None)?.len();
        anyhow::ensure!(total == known.len(), "a run belongs to no known occurrence");
        Ok(state)
    }
}

// The seed is fixed so that CI is reproducible. Change it locally to explore other traces.
#[quint_run(
    spec = "spec/scheduler.qnt",
    step = "replayStep",
    max_samples = 500,
    max_steps = 30,
    seed = "211"
)]
#[ignore = "requires Quint; run `npm run mbt`"]
fn store_follows_the_scheduler_specification() -> impl Driver {
    StoreDriver::default()
}
