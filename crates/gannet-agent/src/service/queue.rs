//! Which copies run now: one per target disk at a time, the others wait in
//! the order they were started. A copy to several targets waits until all
//! its disks are free and takes them together; copies behind it do not
//! overtake it on any of them.

use std::collections::HashSet;

use super::*;

/// Copies and checks that wait for their disks, oldest first.
#[derive(Debug, Default)]
pub(super) struct Queue(Vec<Waiting>);

/// The work of the jobs it is given, on a thread of its own.
type Work = Box<dyn FnOnce(Vec<Arc<Job>>) + Send>;

struct Waiting {
    /// The jobs that start together. One that is paused or cancelled
    /// meanwhile leaves.
    jobs: Vec<Arc<Job>>,
    work: Work,
}

impl std::fmt::Debug for Waiting {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let ids: Vec<u64> = self.jobs.iter().map(|j| j.id).collect();
        write!(f, "Waiting({ids:?})")
    }
}

impl Queue {
    /// Take out what can start, with `taken` being the disks in use.
    fn next(&mut self, taken: HashSet<String>) -> Vec<Waiting> {
        self.0.retain(|w| !w.jobs.is_empty());
        let disks = |w: &Waiting| w.jobs.iter().filter_map(|j| j.disk.clone()).collect();
        let mut free = can_start(self.0.iter().map(disks), taken).into_iter();
        self.0
            .extract_if(.., |_| free.next().unwrap_or(false))
            .collect()
    }
}

/// Which of those that wait for these disks can start now.
fn can_start(waiting: impl Iterator<Item = Vec<String>>, mut taken: HashSet<String>) -> Vec<bool> {
    waiting
        .map(|disks| {
            let free = !disks.iter().any(|d| taken.contains(d));
            // Also the disks of one that has to wait: it keeps its place.
            taken.extend(disks);
            free
        })
        .collect()
}

impl Inner {
    /// Start `jobs` together with `work`, now or once their disks are free.
    pub(super) fn launch(
        &self,
        jobs: Vec<Arc<Job>>,
        work: impl FnOnce(Vec<Arc<Job>>) + Send + 'static,
    ) {
        let mut queue = lock(&self.queue);
        for j in &jobs {
            j.queued.store(true, Ordering::Relaxed);
        }
        queue.0.push(Waiting {
            jobs: jobs.clone(),
            work: Box::new(work),
        });
        let start = self.next(&mut queue);
        if let Some(first) = jobs.first().filter(|j| j.is_queued()) {
            let disks: Vec<_> = jobs.iter().filter_map(|j| j.disk.as_ref()).collect();
            let check = lock(&self.jobs).values().any(|j| {
                j.id < first.id
                    && j.check.is_some()
                    && j.is_running()
                    && j.disk.as_ref().is_some_and(|d| disks.contains(&d))
            });
            let what = match check {
                false => "the copy to the same disk",
                true => "the check on the same disk",
            };
            for j in &jobs {
                j.note("info", format!("Queued: waits for {what}"));
            }
        }
        drop(queue);
        run_all(start);
    }

    /// Start what waited for a disk that is free now.
    pub(super) fn launch_next(&self) {
        let start = self.next(&mut lock(&self.queue));
        run_all(start);
    }

    fn next(&self, queue: &mut Queue) -> Vec<Waiting> {
        let taken = lock(&self.jobs)
            .values()
            .filter(|j| j.is_running() && !j.is_queued())
            .filter_map(|j| j.disk.clone())
            .collect();
        let start = queue.next(taken);
        for j in start.iter().flat_map(|w| &w.jobs) {
            j.queued.store(false, Ordering::Relaxed);
        }
        start
    }

    /// Take `job` out of the queue; `false` if it does not wait there. It
    /// stays marked as queued until it has an outcome.
    pub(super) fn leave_queue(&self, job: &Job) -> bool {
        let mut queue = lock(&self.queue);
        let before: usize = queue.0.iter().map(|w| w.jobs.len()).sum();
        for w in &mut queue.0 {
            w.jobs.retain(|j| j.id != job.id);
        }
        before > queue.0.iter().map(|w| w.jobs.len()).sum()
    }
}

fn run_all(start: Vec<Waiting>) {
    for w in start {
        std::thread::spawn(move || (w.work)(w.jobs));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_copy_takes_all_its_disks_and_keeps_its_place() {
        let starts = |taken: &str, waiting: &[&str]| {
            let disks = |s: &str| s.chars().map(String::from).collect::<Vec<_>>();
            can_start(
                waiting.iter().map(|w| disks(w)),
                disks(taken).into_iter().collect(),
            )
        };
        assert_eq!(starts("", &["d", "e", "d"]), [true, true, false]);
        // To D and E, with D in use: it waits, and nobody overtakes it on E.
        assert_eq!(starts("d", &["de", "e", "f"]), [false, false, true]);
        assert_eq!(starts("", &["de", "e", "f"]), [true, false, true]);
        // Two targets on one disk, and a copy from another PC, which waits
        // for none.
        assert_eq!(starts("", &["dd"]), [true]);
        assert_eq!(starts("d", &["", "d"]), [true, false]);
    }
}
