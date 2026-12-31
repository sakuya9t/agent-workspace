# Job queue

Status: **JOBS-1, JOBS-UI and JOBS-2 are live** (since 2026-12-27), see
[As built](#as-built), with ComfyUI as a service that Comfy Studio takes turns
for. Of JOBS-3, the reminder for unqueued work and the badges are live since
2026-12-28, the limits for sessions and the
[share of the queue](#the-share-of-the-queue) included; since 2026-12-30 also
the limit for containers, a new wording of the reminder, one Jobs button for all
hosts, the share over time, and that a job past the head wait limit no longer
holds others back while it has to wait for another one ([Order](#order)). Built
on 2026-12-30 and not live yet: [small jobs don't wait in line](#small-jobs), no
size of work is free of the queue any more ([the note](#the-note)), and a smaller
margin over the last peak of a large job
([Getting the size right](#getting-the-size-right-next-time)).
Backlog rows **JOBS-1**, **JOBS-UI**, **JOBS-2**, **JOBS-3**. Set-up:
[`setup.md`](setup.md#the-job-queue).

Sessions on one machine share its RAM and its GPU memory. A training run, a
ComfyUI render or a large build started by one session can exhaust the machine
and get another session's work killed. The job queue is how sessions take turns:
a session says what a heavy job needs, ASM starts the job when that much is
free, and a job that grows past what it declared is held back before it can
take anything else down.

## Why

Measured on the development host on 2026-12-04 (92 GB RAM, one 12 GB GPU, 1 GB
of swap that is always full, no early OOM killer):

| Consumer | RAM | GPU memory |
| --- | --- | --- |
| ComfyUI (`comfyui-headless.service`, a systemd user unit) | ~50 GB | 3.5 GB |
| momo-voice service | ~3.8 GB | 5.9 GB |
| 15 ASM sessions (agents 4.4 GB, their child processes the rest) | ~10 GB | — |

Idle sessions are cheap. The machine runs out when two heavy jobs overlap on
top of what the shared services hold:

- 2026-11-25: the kernel killed ComfyUI in the middle of a render.
- 2026-12-01: a 13 GB training run started beside a render while ComfyUI held
  43 GB. Available memory fell to 2 GB and background shells were killed.
- 2026-12-22 to 2026-12-26: the machine ran out of memory six times. User
  services were killed each time, and three times the user's systemd manager
  with them ([When the user's systemd manager
  dies](#when-the-users-systemd-manager-dies)).

The sessions then built their own turn-taking: one lock file
(`~/.local/share/gpu-turn/lock`, taken with `flock`), a `holder` file naming who
has it, and rules agreed between two sessions and kept in their project
memories. It works, and it shows what ASM should own:

1. **It is one lock.** Two jobs that fit together still run one after the
   other. On 2026-12-02 a session waited over two hours for one render. The
   rule "hold the lock only until the run reaches full size" exists because a
   lock can't express "I will peak at 13 GB".
2. **Every script guesses.** Each one reads free memory itself, estimates how
   much the running job will still grow, and tries not to count models ComfyUI
   already holds twice.
3. **Only sessions that know the convention take part.** A new project, or an
   agent that never read those memories, doesn't.
4. **Nobody can free ComfyUI's cache.** It holds 40 to 47 GB of models, and no
   single session can tell whether another is in the middle of a render.
5. **Waiting is invisible.** Who waits is only in `/proc/locks`.

Sessions know what their jobs need. What is missing is one place that sees
every session's needs at once.

## Model

- **Job.** A command a session runs through the queue. It declares its *peak*
  needs: RAM, GPU memory, CPUs, and whether it needs the GPU to itself. It
  can carry a stable `name` (used for history), a `why` line for people, and
  a priority.
- **Owner.** The session that started the job, labelled as forum posts are
  (`claude (74b9ace0)`). A job started outside every session belongs to
  `user`.
- **State.** `queued` → `running` → one of:

  | End state | Meaning |
  | --- | --- |
  | `done` | the command exited with success |
  | `failed` | the command failed, or its work was lost |
  | `cancelled` | its owner or the user ended it, with `job cancel` or a signal |
  | `killed` | it passed its hard ceiling |
  | `stopped` | the daemon ended it to free memory for another job |

  A running job can be `paused` and return to `running`.
- **Reservation.** What the job declared. While the job runs, the part it has
  not yet used is its **owed growth**.
- **Hard ceiling.** The most RAM the kernel lets the job hold: the declared
  size plus a margin of 10%, at least 512 MB.
- **TTL.** How long the job runs before its owner is asked whether it is
  still needed ([When a job's TTL runs out](#when-a-jobs-ttl-runs-out)).
- **Service.** A long-running process that jobs send work to instead of doing
  it themselves. ComfyUI is the one that matters on this host. A service is
  configured, not discovered ([Services](#services)).
- **Reserve.** Memory the queue never hands out. It covers the desktop and
  work that didn't go through the queue.

The queue belongs to the host, not to a workspace. Sessions in different
workspaces share the same RAM, so there is one queue per host. A workspace
that spans hosts sees one queue per host ([Several hosts](#several-hosts)).

## Admission

A job asks for up to four resources. They fall into two kinds, and the queue
treats the kinds differently:

| Resource | Kind | Running short means | Asked with | How the queue holds a job to it |
| --- | --- | --- | --- | --- |
| RAM | memory | something is killed | `--ram 13G` | soft and hard limit on the job's cgroup |
| GPU memory | memory | an allocation fails | `--vram 6G` | sampling only; the kernel can't limit it |
| CPU | time | jobs run slower | `--cpus 8` | CPU weight on the job's cgroup |
| GPU compute | time | jobs run slower | `--gpu shared` or `--gpu exclusive` | admission only |

### Memory

RAM and GPU memory are admitted strictly. For each one the job declares:

```text
need  <=  free now  −  owed growth of every running job  −  reserve
```

| | RAM | GPU memory |
| --- | --- | --- |
| Free now | the kernel's `MemAvailable` | what the driver reports free (NVML, or `nvidia-smi`), for each GPU separately ([Several GPUs](#several-gpus)) |
| A new job's need | its hard ceiling | its declared size |
| A running job's owed growth | its hard ceiling less what it holds | its declared size less what it uses |

- **Free memory is measured, not kept as a fixed budget.** Everything outside
  the queue (the agents, their builds, the desktop, a service's loaded
  models) is counted without anyone declaring it.
- **Owed growth lets jobs start side by side.** A job that has just started
  uses almost nothing yet, and its whole reservation is still owed. The next
  job is checked against that, not against a snapshot that will be wrong a
  minute later.
- **RAM is counted up to the hard ceiling.** The ceiling is the most the
  kernel will ever let the job hold, so what is admitted can't add up to
  more than the host has, however slowly the daemon reacts. The margins of
  all running jobs are budgeted and don't come out of the reserve.
- **"Holds" leaves out memory the kernel can take back:** the job's file
  cache and reclaimable kernel memory. It is `memory.current` less
  `file − shmem` and `slab_reclaimable`, from the cgroup's `memory.stat`.
  That memory is already part of `MemAvailable`, and counting it as held too
  would count it twice in the job's favour. A job that has read 15 GB of
  data files would seem to be owed 15 GB less, and when it replaced that
  cache with its own data it would take RAM promised to another job. The
  same figure decides whether a job has overrun: a job at its line because
  of file cache isn't over its reservation, and the kernel drops the cache
  for it.

Example: 60 GB available, 8 GB reserve. Each job declares 20 GB, so its
ceiling is 22.

| Moment | Available | Owed | Room | Result |
| --- | --- | --- | --- | --- |
| A asks | 60 | 0 | 52 | A starts |
| B asks (A has reached 5) | 55 | 17 | 30 | B starts beside A |
| C asks (A and B both at 20) | 20 | 4 | 8 | C queues |
| A ends | 40 | 2 | 30 | C starts |

### CPU and GPU compute

Time resources can't kill anything, so they are shared, not walled off.

**CPU.** `--cpus` is a unit of admission and a share, not a guaranteed
minimum.

- A job starts when the CPUs asked for by running jobs, plus its own, are at
  most the host's cores less a reserve (default 4). A job that declares none
  counts as 1.
- Each job's cgroup gets a CPU weight in proportion to what it asked for, and
  no cap. The CPU time the jobs get together is divided between them in
  those proportions, and cores nobody is using are open to any job.
- Weights compare a job with its siblings. Jobs are weighed against each
  other exactly. Against work outside the queue they are weighed as one
  group: all jobs together against the login session, where the agents and
  their builds run, at equal weight. With nothing else busy, every job gets
  at least the cores it asked for. Sessions in cgroups of their own make the
  weights hold against unqueued work too
  ([Unqueued work](#unqueued-work-and-limits-per-session)).

**GPU compute.** The driver can't divide a GPU's time by share, and it
reports no dependable figure for how much each process uses, so the queue
doesn't deal in percentages.

- A job that declares GPU memory is `shared` unless it says otherwise. Up to
  `gpu_shared_max` shared jobs (default 2) run on one GPU together, each
  slower than it would be alone.
- An `exclusive` job runs with no other queued job on that GPU.
- Processes outside the queue (a service between jobs, the desktop) still
  use the GPU.

### A request that can never fit

A job that asks for more than the host has (total minus the reserve, for any
resource) is refused at once, with the host's capacity in the message and an
exit code of its own. It never waits in the queue. The same check answers
"would this fit here" for another host ([Several hosts](#several-hosts)).

### Several resources at once

- **All or nothing.** A job starts only when every resource it asked for is
  there at the same moment. It never holds one resource while it waits for
  another. So two queued jobs can't block each other, and nothing sits
  reserved and unused.
- **A job blocked on one resource doesn't block the others.** A build that
  needs CPUs and RAM starts beside a render that is waiting for GPU memory.
  `job list` names what each queued job is short of.
- **Fair between sessions.** When jobs of equal priority compete, the next
  one comes from the session that holds the least. "Holds" is the session's
  *dominant share*: across the four resources, the largest fraction of the
  host that its running jobs have reserved. An exclusive GPU job counts as
  the whole GPU.

  | Session | Holds | Dominant share |
  | --- | --- | --- |
  | A | 40 of 52 GB of RAM, little CPU | 77% |
  | B | 8 of 28 CPUs, 3 of 11 GB of GPU memory | 29%, so B goes first |

  One session can't fill the machine with RAM-heavy jobs and then also take
  the GPU ahead of a session that has been waiting for it.

### Order

- **The automatic order:** higher priority first, then the session with the
  smallest dominant share, then first come. The user can set the order by
  hand ([The Jobs view](#the-jobs-view)).
- **Backfill.** A job further back starts if everything it asked for fits
  now. Without this a 2 GB evaluation would wait behind a 40 GB render for
  nothing.
- **Head wait limit.** A job that has waited longer than `head_wait_max`
  (default 10 minutes) moves to the front, oldest first, and from then on no
  job starts that would delay it. A later job still starts if, with that job
  counted at its full reservation, the waiting job fits as well as before in
  every resource. So a build that needs only CPUs and RAM passes a job that
  waits for GPU memory, as long as it leaves the RAM that job needs. The
  limit stops a stream of small jobs from starving a job that needs a lot of
  several resources at once.
- **Only those that can run side by side.** Several jobs can be past the limit
  at once. From the front, each is kept from being delayed only if it would fit
  beside those before it that are, with every running job over. One that
  wouldn't has to wait for them whatever starts now, so holding small jobs back
  for it gains nothing. Its turn comes when the one ahead has started.

  | In line, past the limit | Asks, margin included | Kept from being delayed |
  | --- | --- | --- |
  | 1 | 33 GB of RAM, 9 GB of GPU memory | yes: it waits for the GPU |
  | 2 | 50 GB of RAM, 9 GB of GPU memory | no: one GPU holds one of the two |

  With 44 GB to hand out, jobs of up to 11 GB start. Until 2026-12-30 number 2
  counted as well: it lacked 6 GB, so nothing that takes any RAM started. In a
  replay of 971 jobs of two days, with 57 GB to hand out, the small ones that
  waited over 5 minutes went from 11% to 5%, and no large job waited longer.
  With no limit at all they were 3%, but the longest wait of a job of 24 GB or
  more went from 40 to 61 minutes.
- **A wait the queue can't end.** The limit only helps when queued jobs are
  what stands in the way. If the waiting job wouldn't fit even with no queued
  job running and every idle service reclaimed, something outside the queue
  holds the memory (momo-voice's 6 GB of GPU memory, for one). The job keeps
  its place, its CLI says what holds the memory, and it holds nobody back.
- **A paused job that needs more room is served before any queued job**
  ([overrun](#when-a-job-grows-past-its-reservation)), but for small ones.

### Small jobs

A job that declares at most 4 GB of RAM and 4 CPUs, and neither GPU memory nor a
service, starts whoever is in line:

| | |
| --- | --- |
| For each session | one at a time. Its next one waits in line like any job, and is told which job it waits for |
| For all sessions | what they declared adds up to at most 8 GB |
| Free memory | what is free and owed to nobody covers it and leaves the floor (3 GB). The reserve isn't kept from it |
| CPUs | all of the host's, the ones kept back included |
| Past 4 GB | it grows only out of room beside the whole reserve, like every job, and is paused without |

**Why.** From 13:00 on 2026-12-30, ComfyUI renders of 50 GB ran nearly without a
break. A small job waited for half an hour, and more were given up than run. The
sessions then cut their work to what the note let them run outside the queue, and
said so in about 20 places: "each step stays within 4 GB and 4 CPUs, so I take the
job out of the queue and run it directly". In hours with such a render 52 % of
the CPU time went through the queue, and 85 % in the others. The CPUs weren't
short: the queue had given out 14 to 18 of 28. As a job the same work takes no
more than it took outside, where the reserve was there for it too, but it is
counted, held to its size and seen.

**What keeps it from doing harm:**

- **A job that only small ones keep waiting goes first.** If one that is past the
  head wait limit, or placed by the user, would fit without the small jobs that
  run, no other small one starts until it has. Otherwise a stream of them could
  keep it waiting for good.
- **A small job that outgrew 4 GB doesn't stop the others.** While a paused job
  waits for room nothing starts but small ones, and those only if a job that isn't
  small still runs and could make that room by ending. If none does, nothing
  starts, so that [a stuck queue](#a-pause-doesnt-give-memory-back) is still
  noticed. Of 398 jobs of that size, 3 grew past 4 GB.
- **The user's holds count.** A held job doesn't start, and none does while the
  whole queue is held.

A replay of 228 jobs from 10:00 of that day on, with 61 GB to hand out:

| | Small jobs that waited over 5 minutes | Longest wait of a small job | Longest wait for the GPU |
| --- | --- | --- | --- |
| as it was | 71 % | 73 min | 160 min |
| with the smaller [margin](#getting-the-size-right-next-time) | 38 % | 53 min | 160 min |
| small jobs past the line | 38 % | 39 min | 160 min |
| both | 9 % | 16 min | 160 min |

Only 34 of them were small. There will be more now that such work belongs in the
queue, and each session still has one at a time.

`ASM_JOBS_SMALL_RAM=0` turns it off ([`setup.md`](setup.md#the-job-queue)), and the
note to agents then doesn't promise it. In the code: `past_the_line` in
`jobs/admit.rs`. Whether a running job is small is told from its size alone, not from
how it started, so nothing is kept about it. Test: `scripts/job-small-test.mjs`.

## How a job runs

`asm-daemon job run … -- <command>` does this:

1. **Registers the job** with the daemon. If it doesn't fit yet, the CLI
   prints one line saying what it waits for, then a line whenever that
   changes.
2. **Makes a cgroup for the job** when the daemon grants it, as a transient
   systemd scope. The scope doesn't start the command. It starts a small
   step, `job start`:

   ```text
   systemd-run --user --scope --collect --slice=asm-jobs.slice \
     --unit=asm-job-<id> -p MemoryHigh=<declared> -p MemoryMax=<ceiling> \
     -p CPUWeight=<100 per CPU asked for> \
     -- asm-daemon job start <id> -- <command>
   ```

3. **Redeems the grant from inside the scope.** `job start` asks the queue's
   owner whether the grant still holds. The owner checks it, writes to the
   journal that this scope carries the job, and only then answers yes.
   `job start` then replaces itself with the command. If the grant is no
   longer good, it exits and the command never runs. A CLI that was
   suspended after its grant therefore can't wake up later, after the owner
   has given the memory to another job, and start anyway.
4. **Stays as the parent.** The CLI prints the daemon's notices about the job
   on stderr, where the agent reads them with the job's own output, and
   exits with the command's exit code. The command stays a child of the
   shell that ran `job run`: its output, exit code, working directory,
   environment and Ctrl-C behave as if the wrapper weren't there. If the
   command has exited and the job still has processes 5 seconds later, the
   CLI says so before it exits
   ([When a job's TTL runs out](#when-a-jobs-ttl-runs-out)).

**The job is its cgroup.**

- `memory.current` counts every process in it, whatever its parentage, so
  the job's memory is measurable and limitable.
- The cgroup files belong to the user, so the daemon reads and writes them
  directly.
- The job is over when its cgroup is empty, not when the CLI exits. A job
  that detaches from the shell stays reserved for as long as it lives, and a
  CLI that is killed can't leave a reservation behind. A job sent to a
  service has a second condition, because its work isn't in its cgroup
  ([Services](#services)). So has one with [containers](#containers).

**Leaving the queue.** Ctrl-C or a dropped connection while `queued` cancels
the job. `--max-wait <duration>` gives up after that long, with exit code 75.

**What the job is given.** Set by `job run` in the job's environment, and
nowhere else:

| Variable | For |
| --- | --- |
| `ASM_JOB_ID`, `ASM_JOB_ATTEMPT` | which job this is, and which run of it |
| `ASM_JOB_LABEL` | `docker run -d --label $ASM_JOB_LABEL`: the container is this job's ([Containers](#containers)) |
| `ASM_JOB_STOP_FILE`, `ASM_JOB_SAVED_FILE` | being asked to stop, and confirming a checkpoint ([Stopping](#stopping-a-job-so-that-it-can-save)) |
| `CUDA_VISIBLE_DEVICES` | the GPUs the job was given, by UUID |
| `ASM_SERVICE_URL`, `ASM_SERVICE_CLIENT_ID` | a service job: where the service is, and the name its prompts carry |

**A job inside a job.** A script that runs under `job run` may itself call
`job run`, for example through a wrapper it uses. The inner job can't be
queued: it would wait behind its own parent, which waits for it, and neither
is paused for memory, so nothing would report them as stuck. The daemon
recognises the case from the caller's cgroup, with `ASM_JOB_ID` as the hint.

| The inner request | Result |
| --- | --- |
| Asks for no more of any resource than the outer job declared, and for no service, GPU or exclusive use the outer job doesn't hold | The command runs inside the outer job's cgroup, under its reservation. The CLI says so |
| Asks for more, or for something else | Refused at once, with the advice to reserve once at the outer boundary |

The inner job has no TTL of its own. The outer job's counts for both.

### Containers

`docker run` only asks Docker's service for a container, which runs in a cgroup
under `/system.slice`, outside the job's. On 2026-12-28 a job that reserved 24 GB
had twelve of them holding 19 GB, and was measured at 0.2 GB. What it had
reserved was still owed to it, and what its containers held was gone as well, so
the same memory was missing twice and other jobs waited for it. So the queue
looks for the containers of its jobs:

| How it knows | Counted | Paused and stopped with the job |
| --- | --- | --- |
| The job runs `docker run --name x`, or `docker compose up` in the project's folder, and the container has that name or project | yes | yes |
| The label from `$ASM_JOB_LABEL`, for `docker run -d` | yes | yes |
| The job runs `docker run` without a name, and a container with that image and command appeared just after | yes, while that command runs | no: it could be another's |
| `docker run -d` without the label | no: the command is gone before anyone can look | no |

- **Counted** are memory, CPU time and GPU memory. A container that outgrows the
  job's reservation is an [overrun](#when-a-job-grows-past-its-reservation) like
  any: the job gets more, or is paused with its containers. There is no hard
  ceiling for it, because its cgroup belongs to root. `docker run --memory` sets
  one.
- **The job isn't over while a container that is surely its own runs.** That is
  what a `docker run` leaves that was killed outright. Like processes left behind
  it is [reviewed](#what-starts-a-review), and nothing is stopped for it.
- **A stop** goes to the `docker` command, which passes `SIGTERM` on. A container
  without one gets it from the queue. When the time to save is over, the container
  is killed with the job.
- **Docker is asked only about containers that are new** while a job runs. Whether
  there are new ones shows in the cgroup tree. If it doesn't answer, it is left
  alone for 30 s.
- **`job who`** names the job. For a container of no job it names the session
  whose `docker run` started it, or else, as probable, the session whose folder is
  mounted in it.

Not covered: what `docker build` uses, Podman, a Docker whose containers aren't
under `/system.slice` or `/docker` in the cgroup tree, and one that the daemon's
user may not ask. Containers that a session starts outside every job have a
limit and count in the [nudge](#unqueued-work-and-limits-per-session).

## When a job's TTL runs out

A job holds its reservation until its cgroup is empty. Two kinds of job
would hold it for nothing:

- **a command that hangs;**
- **a command that has ended and left a process behind,** such as a build
  tool's background server. The job stays reserved at its full declared size
  for a process that may use a fraction of it.

The daemon can't tell either from real work. A run that waits for a download
looks like one that hangs, and a process left behind can be the job itself,
detached on purpose. The owning session knows. So every job has a TTL, and
when it runs out the owner reviews the job: is it over, and should its
resources be released?

**The TTL is not a limit.** No job is killed because its TTL ran out. By
default, the most that happens without an answer is that a low-priority job
saves and gives way to one that waits
([below](#a-low-priority-job-gives-way)).

- **Set with** `--ttl 6h`: how long the job should take, with some margin.
  The default is `job_ttl` (2 hours).
- **Bounds.** A shorter TTL than `ttl_min` (10 minutes) is raised to it and
  a longer one than `ttl_max` (12 hours) is lowered to it, and the CLI says
  so. Every running job is therefore looked at at least twice a day.
- **Only running time counts,** not time spent queued or paused.

### What starts a review

| Cause | When |
| --- | --- |
| The TTL ran out | always, unless the job [gives way](#a-low-priority-job-gives-way) |
| The command has exited and the job still has processes | 5 seconds after it exited. Not for a job submitted with `--detach`, which says that this is meant |
| The job does nothing | it has used less than 1% of one core for `idle_review` (20 minutes). At most once in each TTL. Not for a paused job, nor for a service job, whose client only waits |

A job has one open review at a time. Another cause that comes up meanwhile
is added to it.

### What the owner is asked

The notice gives what the daemon can measure and the commands to answer
with:

> Job 41 (`train-lora`) has run for its TTL of 2 h. It holds 20 GB of RAM
> and 6 GB of GPU memory, and 2 jobs are waiting. Its command is still
> running. CPU used in the last 20 minutes: none. Check whether it is still
> working, then answer: `job keep 41 [--ttl D]` if it is needed,
> `job cancel 41` if it is over or hung.

When the command has exited, the notice gives its exit code and lists the
processes that are left, each with its pid, command line, age and memory.
Low activity is a fact in the notice and never a verdict. The daemon has no
dependable figure for how busy a process keeps the GPU, and the notice says
so for a job that declared GPU memory.

| The owner answers | Meaning | Effect |
| --- | --- | --- |
| `job keep <id> [--ttl D]` | still needed | a new TTL starts now, as long as the last one unless `--ttl` says otherwise |
| `job keep <id> --ram S [--vram S]` | what is left should live on, and needs less | the same, and the reservation and hard ceiling come down to that size. The rest is free at once. Only downwards, and refused below what the job holds now plus the margin, where the kernel would kill it |
| `job cancel <id>` | over, or hung | the job is stopped and everything it held is released |
| `job cancel --requeue <id>` | needed, but it can wait | the job is asked to save, stopped, released, and queued again, [for more](#going-back-in-line-for-more) with `--ram S` |

**When the command had already exited,** `job cancel` only clears up. The
processes left behind get `SIGTERM` and are killed 10 seconds later, and the
job ends as the command did, `done` or `failed`, not as `cancelled`. A
`--detach` job is stopped by the normal steps
([Stopping a job so that it can save](#stopping-a-job-so-that-it-can-save)).

### A low-priority job gives way

A job with a priority below normal has said that it can wait. When its TTL
runs out while another job needs the room, the daemon doesn't ask. It makes
the job save, releases what it held and puts it back in the queue. All of
these must hold:

- its priority is below normal;
- it was submitted with `--resumable`, its command is still running, and it
  isn't a service job;
- a waiting job of the same or a higher priority, not held by the user,
  would start with this job's reservation released.

What follows:

- **It is stopped like any other job**
  ([Stopping a job so that it can save](#stopping-a-job-so-that-it-can-save)),
  and its session is told which job it made way for.
- **It stays out until that job has started.** Its session holds less once
  it is stopped, so by the automatic order the job could otherwise be first
  in line and take the same room back.
- **Then it queues like a job submitted at that moment,** with the
  reservation it had. Its next attempt starts with a new TTL.
- **Low-priority jobs that don't fit together take turns** of one TTL each.

When a condition isn't met, the owner is asked as usual:

- **Nobody is waiting,** or giving way wouldn't let anyone start. Stopping
  the job would only make it save and start again.
- **It can't resume.** Giving way would throw away its work, so that is the
  owner's choice. The notice names the job that waits, and says that
  `job cancel --requeue` starts this one again from the beginning.
- **It gave way before and didn't confirm that it saved.** The daemon
  doesn't try a second time. A job that loses its work at every turn would
  never finish.

### When nobody answers

- **How the owner hears of it.** The CLI prints the notice on stderr. If the
  session hasn't answered by the time it is next idle, ASM types the notice
  into it, once for each review.
- **When there is nobody to ask,** the review goes to the user at once: the
  owning session has ended, is a shell session, or the job belongs to
  `user`.
- **With no answer after `review_wait`** (30 minutes) the job appears under
  "Needs you" in the Jobs view and is marked in `job list`. That includes a
  session that never becomes idle because it waits for the hung job itself.
  The session can still answer.
- **An unanswered review stops nothing by default.** `on_no_answer = "stop"`
  stops the job as `job cancel` does, for a host where nobody is watching.
- **The prompts end.** A review is closed by an answer, by the user, or by
  the end of the job, and an open review is never asked again. A new TTL
  starts only with an answer, so a session that doesn't answer isn't
  prompted a second time for the same job.
- **A daemon restart** changes nothing. The time the TTL runs out and the
  open review are in the journal, along with whether it has been typed.

## When a job grows past its reservation

RAM, for a job in its own cgroup:

1. **The kernel slows it at the line.** `memory.high` is the declared size. A
   job that reaches it is throttled to a crawl. It isn't killed and it isn't
   stopped: it keeps growing slowly, faster the more processes it has.
2. **There is room: the reservation grows.** The daemon raises `memory.high`
   by a step (the larger of 10% and 1 GB) and the job continues. The CLI
   prints `job 41: grew past 10 GB, reservation is now 12 GB`. Room is checked
   with the admission rule, so growth never comes out of what another running
   job is owed.
3. **There is no room: the job is paused.** The daemon freezes the cgroup,
   which is what stops the job from growing, and marks the job `paused`. The
   CLI says so, and ASM types a one-line prompt into the owning session when
   it is idle, the way forum prompts are sent
   (`session_manager/forum_prompt.rs`). The agent knows the job, so it decides
   whether to wait, cancel it, or give back what it holds and
   [queue again for more](#going-back-in-line-for-more). When room appears the daemon
   extends the reservation and thaws the job, before it starts anything
   queued.
4. **One overrunning job is served at a time.** When several jobs are over
   their reservations and the room can't cover them all, the room goes to the
   one that started first until it ends. The others stay paused at their
   current size. Splitting the room would leave each of them short.
5. **The hard ceiling.** `memory.max` sits above `memory.high` by the margin
   and moves with it. A job that reaches the ceiling before the daemon
   extends or freezes it is killed there, inside its own cgroup only. The
   job ends as `killed`, with the reason on the CLI's stderr.

Example for step 4: 52 GB to hand out. A and B both declared 20, a ceiling of
22 each, and both need 26.

| Room is | Ceilings | Outcome |
| --- | --- | --- |
| split evenly | 26 and 26, which holds each job near 23.6 | neither finishes |
| given in turn | A's goes to 30, enough for 26 | A ends, then B gets the same |

**How fast the daemon must be.** The machine's safety doesn't depend on the
daemon's speed, because admission counts every job up to its ceiling. The
job's survival does: a job that the daemon neither extends nor freezes creeps
from the line to its ceiling and is killed there. The daemon has to act
within a second or two of the line being reached
([measurements](#checked-on-the-development-host)).

**GPU memory** can't be limited by the kernel. The daemon samples each job's
processes through the driver every few seconds.

- Over the reservation with room: the reservation grows.
- Without room: the job is paused and its session is told, as for RAM. A
  pause stops further growth and doesn't give memory back.
- Between two samples a job can still take GPU memory that another job was
  promised, and that other job's allocation then fails. This is the one way
  a job can still hurt a neighbour, and it is why a reserve is kept for GPU
  memory too.

### Going back in line for more

A paused job holds its memory for as long as it waits. Its owner can end that
with `job cancel <id> --requeue [--ram S] [--vram S]`: the job is asked to save,
stopped, and queued again for the new size. It starts from its checkpoint, or
from the start if it can't resume.

- **With a size,** that is what it declares from then on, so `job rerun` asks for
  it too. Refused below what the job has taken already, and above what this
  host could ever grant.
- **Without one,** a job that was paused for want of room asks for what it reached
  plus a quarter, as when the queue stops it. Any other keeps what it has.
- **It joins the end of the line,** like a job submitted then. A larger size
  doesn't come with a better place.
- **A session can't raise a running job's reservation or pause a job.** `extend`
  and `pause` are the user's: with them, sessions would take room from each other
  past the line. Going back in line takes none.

### A pause doesn't give memory back

A paused job stops growing and keeps the RAM it has. The development host
has no usable swap, so the kernel has nowhere to move that memory. A pause
therefore only helps when some other job will end and free memory.

It doesn't help when the jobs' true peaks don't fit together at all. Example:
52 GB to hand out, A and B both declared 20 and both need 35. Served in turn,
A's ceiling can reach 30 and no more, because B's ceiling of 22 stays
counted. That holds A near 27. Neither can finish.

**The queue is stuck** when every running job is paused waiting for room and
nothing is left to end. The daemon sees this state exactly. A job the user
paused by hand doesn't count ([The Jobs view](#the-jobs-view)). There are
two ways out. With swap present, the daemon swaps a job out first and stops
one only when that isn't enough.

**Stopping one job.**

- **Which job.** A paused job that can resume (`--resumable`) before one
  that can't, since it loses almost nothing. Among equals the one that
  started last, since it has lost the least work. Only a job that overran
  can be picked; a job inside its reservation is never stopped for another.
- **How.** The job isn't simply killed: it is told, given room and time to
  save, and then stopped
  ([Stopping a job so that it can save](#stopping-a-job-so-that-it-can-save)).
  It ends as `stopped`, and its session is told why and what size it had
  reached.
- **It stays out** until the job it made way for has ended. Started sooner,
  it would meet the survivor at the same point again as soon as the survivor
  had taken one step of growth. A new `job run` for the same command waits
  the same way.
- **Running it again is the session's choice.** A command run twice may
  repeat what it already did (an upload, rows appended to a file), so the
  daemon doesn't rerun it by default. A job submitted with `--rerun` or
  `--resumable` is queued again by the daemon, with a larger reservation
  ([Getting the size right next time](#getting-the-size-right-next-time)).

**Without the user.** The setting `on_stuck` decides what happens when
nobody answers:

| `on_stuck` | Behaviour |
| --- | --- |
| `"ask"` | waits for the user, however long; for hosts where someone is watching |
| `"stop"` | the daemon stops a job at once, chosen as above |
| `"ask-then-stop"` | asks, and acts as `"stop"` after `stuck_wait` (10 minutes) with no answer |

When the queue waits for the user, the sessions of all the stuck jobs are
told at the start of the wait, not at its end. A session can then stop its
own job in good order, or rerun it smaller, before the daemon chooses.

**A job that waits alone.** A single job waiting for room, with nothing else
running, isn't stopped just because it can't grow now. It is judged as at
admission:

| Verdict | Meaning | What happens |
| --- | --- | --- |
| Never | its next step would take it past what the host has in total, less the reserve | it ends as `failed` with that reason and isn't queued again |
| Later | it would fit on this host, and what is in the way is memory held outside the queue, such as a build a session ran directly. That may end | it stays paused, grows when room appears, and is shown under "Needs you" with the choice to wait or to stop it. Nothing is stopped automatically |

A job the user paused by hand is in neither case.

**Swapping a paused job out** needs swap, a one-time change as root.

- The daemon writes the paused job's size to its cgroup's `memory.reclaim`
  file, and the kernel moves that memory to swap.
- The job's reservation is suspended while it is swapped out: it counts as
  holding nothing and being owed nothing, since it is frozen and can't grow.
  Counted as usual, the RAM that came free would be owed straight back to
  the same job, and the other job would gain nothing.
- Before the job is thawed, the daemon takes its whole reservation again
  under the admission rule, ahead of anything queued, and only then thaws
  it. The job reads its memory back as it touches it.
- No work is lost. It costs the time to write and read the memory, about a
  minute per 20 GB on an NVMe disk.
- GPU memory can't be swapped, so this doesn't help there.

## Stopping a job so that it can save

A job that has to be stopped shouldn't lose its work if that can be helped.
Every stop of a running job goes through the steps below: a job the daemon
picks when the queue is stuck, a low-priority job that gives way at its TTL,
the user's Stop in the Jobs view, and a session cancelling its own job.

1. **The stop is written down before anything is changed.** The journal
   records that this attempt is stopping, with the deadline as a clock time,
   the room lent for saving as absolute limits, whether it will be queued
   again, and how the job is to be asked. Each later step is recorded twice:
   when it is intended and when it is done.
2. **The session is told first.** The job's CLI prints what is about to
   happen, why, and by when, and ASM types the same into the owning session.
3. **The job gets room to save, before it runs again.** A frozen job can do
   nothing, not even receive a signal. A job stopped for memory is at its
   limit, and saving takes memory: a model on the GPU is copied into RAM
   before it is written. So the daemon first raises the job's limits by
   everything that is free and that no job is owed, the reserve included,
   and counts that as a reservation like any other. Then it publishes the
   request. Only then does it thaw the job, so the job never runs a step
   without the room or without the request in place.
4. **The job is asked in the one way it chose** ([below](#how-a-job-is-asked)).
5. **It gets time.** `stop_grace`, 2 minutes by default. A job can ask for
   more with `--stop-grace`, up to 10 minutes, because writing a large
   checkpoint takes that long. Nothing else is sent to the job in that time.
   `--now` on a cancel, and "Stop now" in the Jobs view, skip the wait.
6. **Then it is killed**, if it is still there.
7. **The outcome is reported** from what the job confirmed
   ([below](#confirming-a-checkpoint)).
8. **Whether it runs again is decided separately**
   ([below](#whether-it-runs-again)).

**A daemon that takes over in the middle** sees a job that is meant to stop,
not a running job with an oddly large limit. It keeps the same deadline and
makes the recorded state true again, whatever was done before:

- the limits are set again to the recorded values;
- the stop file is created again if it isn't there;
- the job is thawed if it is still frozen, after those two;
- the notice to the session is sent again with the same event id, so a
  session that already has it shows it once.

All of these can be done twice without harm. The signal is the one step that
can't be checked afterwards: if it was intended and not recorded as sent, it
is sent. A job told twice may lose its save, but only when it treats a second
`SIGTERM` as "quit now" and the daemon died in the instant between sending
and recording. A job never told loses it for certain.

### How a job is asked

A job says when it is submitted how it wants to be asked. The ways are not
combined: a signal sent to a job that watches for the file would end it
before it looked.

| The job was submitted with | It is asked by | Meant for |
| --- | --- | --- |
| `--stop-by file` (the default with `--resumable`) | a file appearing at the path in `ASM_JOB_STOP_FILE` | a loop that checks once a step; what the sessions' lock does with `GPU_TURN_GIVE_WAY` |
| `--stop-by signal` (the default otherwise) | `SIGTERM` to the command, or to every process of the job when the command itself has exited | a program with a handler of its own; Slurm and systemd ask this way |
| `--on-stop '<command>'` | that command, run once by a helper outside the job | a trainer that saves when told through an API |

- A job with no handler that is asked by signal ends at once. That is the
  right outcome for a job that never said it could save.
- The stop file is created in every case, with the reason and the deadline
  in it. It is the request that survives a daemon restart.

**Who runs `--on-stop`.** Not the CLI: a job can detach and outlive the CLI
that started it. And no daemon, so a change of owner can't run the command
twice. When such a job starts, the CLI also starts a small helper in a scope
of its own (`asm-job-<id>-<attempt>-stop`), beside the job and not inside it,
so it is neither frozen with the job nor gone with the CLI. The helper keeps
the session's environment and working directory.

The helper belongs to one attempt and ends with it:

| Event | The helper |
| --- | --- |
| The stop file appears | runs the command once and exits |
| The job's cgroup empties with no stop asked | exits |
| The deadline comes | is killed by the daemon with the job's scope, so a command that hangs gets no more time than the job |
| A daemon takes over | is killed if its attempt is over |

The helper's scope has a hard ceiling of its own (`on_stop_ram`, 256 MB
unless `--on-stop-ram` says more), counted in the job's need from the start.
The room lent for saving goes to the job, and the command can't grow outside
what was counted. If the helper is gone when the stop comes, the session is
told that the command couldn't be run, and the job gets its time anyway.

### Confirming a checkpoint

Exiting isn't proof that a job saved: a trainer can exit cleanly without
saving, and the time can run out half way through a write.

- After a checkpoint is written in full, the job creates or touches the file
  named in `ASM_JOB_SAVED_FILE`. It may do so after every checkpoint it
  writes, not only when asked to stop.
- The daemon records the time of the latest confirmation in the journal and
  keeps it across attempts.
- A stop counts as saved when the file was written after the request was
  published.

The session is told one of:

- "saved, confirmed by the job, after 40 s";
- "exited after 40 s; no confirmation that it saved";
- "had to be killed after 2 minutes; its last confirmed checkpoint is from
  14:02, and the 11 minutes since are lost";
- "had to be killed after 2 minutes; no checkpoint was ever confirmed".

The stop file and the saved file belong to one attempt. Their paths contain
the job's id and the attempt's number, and the daemon removes them when the
attempt ends, so a second attempt can't find the first one's stop request and
quit at its first step.

What a job has to do to take part is small:

```python
stop  = os.environ.get("ASM_JOB_STOP_FILE")
saved = os.environ.get("ASM_JOB_SAVED_FILE")
for step in range(start, total):
    train_one_step()
    if stop and os.path.exists(stop):
        save_checkpoint("ckpt.tmp")
        os.replace("ckpt.tmp", "ckpt.pt")   # the old checkpoint stays good until this
        open(saved, "w").close()            # tell ASM the checkpoint is complete
        sys.exit(0)
```

Writing to a second file and renaming it matters. If the time runs out in
the middle of the write, the last good checkpoint is still there for the
next attempt.

### Whether it runs again

| Who stopped it | Runs again? |
| --- | --- |
| The daemon, to free memory for another job | `--rerun`: yes, from the start. `--resumable`: yes, when a checkpoint was ever confirmed. With none confirmed, only if the job is `--rerun` as well |
| Nobody: it was lost with the user's systemd manager | as in the row above, once ([details](#when-the-users-systemd-manager-dies)) |
| Its own session, with `job cancel` | no. Yes with `job cancel --requeue` |
| The user, with Stop | no. Yes with "Stop and queue again" |

- **A session that cancels its training run means it to end,** whatever the
  job said about resuming. A cancel that arrives while the daemon is already
  stopping the job also cancels the run that was going to follow.
- **A resumable job with nothing to resume from** isn't run again by the
  daemon: `--resume-with` would start against a checkpoint that doesn't
  exist. It ends as `stopped`, and its session is told that no checkpoint
  was confirmed and that `job rerun <id>` queues it again from the start. A
  job submitted with both `--resumable` and `--rerun` has already said that
  starting over is acceptable.
- **The next attempt** starts with `ASM_JOB_ATTEMPT=2`. It runs the
  `--resume-with '<command>'` in place of the first command if one was given
  and a checkpoint was confirmed; otherwise the first command. If the job was
  stopped for its size, it asks for more memory than last time
  ([Getting the size right next time](#getting-the-size-right-next-time)).

### Where no warning is possible

- **The hard ceiling.** The kernel kills there without asking. With the
  daemon running, a job is extended or frozen long before it gets that far.
- **An emergency.** When available memory is under the floor, a service
  job's prompts are cancelled at once, and the session is told afterwards.
- **A job that ignores the request** loses whatever it hasn't saved by
  itself. A long job should write checkpoints as it goes as well.
- **A render** can't be saved half way. Its client is told, so it can record
  which outputs were finished.

## Getting the size right next time

The size a job declares is an agent's estimate, and it is often wrong. The
daemon measures the truth. It also has to be the one that remembers it: an
agent's own memory of "that run needed 27 GB" is gone when its context is
summarised or a new session starts, and the old number is still in a script
or a note.

**Every job ends with the comparison.** The CLI's last line, and the job's
history:

- "declared 10 GB of RAM, peaked at 13.4 GB (34% over). Ask for 15 GB."
- "declared 40 GB, peaked at 12 GB. Ask for 14 GB: the other 26 GB kept two
  jobs waiting."
- For a job that was stopped: "reached 27 GB and was still growing. The true
  peak isn't known. Ask for at least 34 GB."

The same goes for GPU memory, and for a service job with the service's
total size. When a job was stopped or killed for its size, the session is
also told to correct the figure where it lives: "if a script or a note says
10 GB, change it there."

**What is remembered.** The measured peaks of the last runs, under the job's
`--name`. A job without a name is remembered under its command and working
directory, so the record exists whether or not agents name their jobs.
`job history --name N` shows declared against measured for past runs and
ends with the request it suggests.

**The next request is corrected, not only commented on.**

| The job asks for | The daemon does |
| --- | --- |
| less than it is known to need | raises it and says so: "you asked for 10 GB; the last run reached 27 GB and was stopped; reserving 34 GB" |
| nothing | takes the last peak plus 10%, and at most 2 GB more than it |
| far more than it ever used | leaves it, and says what it would have started with: "with 14 GB this would start now" |
| the same, with `--as-declared` | takes the job at its word: the job is different (a smaller batch) and the old size doesn't apply |
| anything, with `--guess` | goes by the last run, up or down, and by the figure only if there is none: a program that submits jobs of many kinds can't know their sizes |

- **At most 2 GB more** (since 2026-12-30) because 10% of a large job is what
  small ones need: a render that took 45.7 GB each time was given 51, and now
  gets 47. Of 100 runs whose last peak was over 10 GB, 4 would have outgrown that,
  and 3 outgrew the 10%. A job that was ended while it still grew has no known
  peak, and gets all of the 10%.
- **Raising is automatic** because the failure it prevents is the common
  one: the agent reads the old figure from where it was written down and
  repeats the overrun.
- **Lowering isn't automatic,** because a job that is given too little gets
  killed, and one that is given too much only makes others wait.
- **A job the daemon queues again after stopping it for its size** gets the
  same correction: what it reached plus a quarter, since it was still
  growing. A job that gave way at its TTL keeps the reservation it had.

## Services

A job that sends its work to a service (`--service comfyui`) uses the
service's memory, not its own.

- **What is declared.** `--ram` and `--vram` are the service's *total* size at
  the job's peak ("this workflow takes ComfyUI to 45 GB and 9 GB of GPU
  memory"), not an increase. Owed growth is `max(0, declared − the service's
  size now)`, so models the service already holds aren't counted twice.
- **Where it is measured.** On the service's cgroup (the systemd unit's), not
  the job's. The job's own command, a client that submits work and waits, is
  small. It gets a cgroup for measurement, with no limit.
- **One job per service at a time** (`slots = 1`). ComfyUI runs one prompt at
  a time anyway. Queuing in ASM instead of inside ComfyUI makes the wait
  visible and keeps the measurement attributable to one job.
- **Memory held permanently needs no entry.** A service with no reclaim
  action, such as momo-voice, isn't configured. Its memory is simply not
  free.

### Work from outside ASM

ComfyUI is also used directly: from its own page, or by a tool that skips
the queue. The job starts with `ASM_SERVICE_CLIENT_ID` and passes it as the
`client_id` of the prompts it submits. `GET /queue` lists each running and
pending prompt with its id and client id, so the daemon can tell the job's
prompts from everyone else's. The two lists are used for different things:

- **The running prompt says whose growth it is.** While a job's own prompt
  is the one executing, the service's growth is charged to that job and the
  overrun rules apply to it, whatever else is waiting. While someone else's
  prompt is executing, nothing is charged to the job, and the daemon cancels
  nothing: it tells the user.
- **Pending prompts only say whether the slot is free.** While the queue
  holds a prompt that isn't a queued job's, running or pending, no new job
  is given the slot, and the Jobs view says "in use from outside ASM".

### When a service job is over

The job's command is only a client. It can exit or crash right after it has
submitted a render, while ComfyUI goes on to load the models and reach the
peak. An empty cgroup therefore doesn't end a service job. It is over when
its cgroup is empty *and* the service reports a final outcome for every
prompt the job submitted.

- **The id comes first.** Before it submits a prompt, the client asks for
  an id with `asm-daemon job prompt-id`. The daemon writes that id to the
  journal against the job and its service instance, then prints it. The
  client sends it as the prompt's `prompt_id`; the ComfyUI on this host
  accepts an id from the caller. So the daemon knows what to look for
  before anything is sent, and doesn't depend on catching the prompt in
  the queue.
- **Each id is followed to an outcome.**

  | The id is found in | It is |
  | --- | --- |
  | `GET /queue` | accepted |
  | `GET /history/<id>` | ended, with success or error. This covers a prompt answered from cache that ends between two looks |
  | neither, after it was in the queue | gone: taken out, or over and its history deleted. Comfy Studio deletes the history of a render once it has the result, which can be before the next look. If the client was still there, its exit code decides |
  | neither, and never seen, 5 s after the last of the job's processes ended, and the client exited with success | over between two looks, and its history deleted. The client had its result, so it counts as done |
  | neither, and never seen | `unknown`: perhaps never sent, perhaps refused, perhaps still on its way in. ComfyUI checks a prompt before it queues it, so a client can send one and die before it appears anywhere |

- **Until every id has an outcome or has been released,** the job keeps the
  slot, its reservation and its place in `job list --mine`, and `job cancel`
  still removes its prompts.
- **How it ends.** `done` only if the client exited with success and every
  id ended in success, or is gone and the client knows how it ended (above).
  Any error, any other `unknown`, or a client that failed without one confirmed
  prompt, makes it `failed`, with the reason and the client's exit code.

**An unknown prompt of a client that failed or was killed keeps what the job
holds.** Releasing the slot and the reservation would be wrong, because the
prompt may still be accepted, and the slot isn't the only thing at stake.
Example: 40 GB free, and the unconfirmed render could take ComfyUI up by 22 GB. A build that needs 30 GB
has to wait. If the 22 GB were released, the build would start, the render
would arrive after all, and together they would need 52 GB of the 40.
Noticing the render then is too late: the build already has its RAM.

So the job stays `running`, marked "client gone", keeps its reservation, and
appears under "Needs you". Jobs that fit beside that reservation go on as
usual. It is settled by one of:

- the id turning up, which decides it one way or the other;
- proof that it can't be accepted any more: that service instance has been
  restarted since;
- the owning session cancelling the job, or the user releasing it in the
  Jobs view. Its session is told at once that its client died with a prompt
  unconfirmed, so on a host nobody is watching the agent can settle it. The
  Jobs view states the risk before a release.

**A cancelled or released id is still watched.** If it turns up later, the
daemon removes it from the service's queue, or interrupts it, as soon as it
sees it, and tells the session and the user. The reservation is already gone
by then, so this narrows the risk above and doesn't remove it.

**Releasing by time is off by default.** `unknown_release = "10m"` turns it
on, for a host where a blocked service is worse than that risk. A prompt
released this way is watched and removed in the same way.

**Clients that pass less.**

| The client passes | It is followed |
| --- | --- |
| ids from `job prompt-id` | exactly |
| only the client id | as well as that allows: a prompt that is answered from cache, or sent just before the client dies, can be missed |
| neither | not at all. The job ends when its cgroup empties, and its prompts then count as work from outside ASM: they keep the slot taken and their memory is measured, but nothing is reserved for them |

### Memory in a service

A service's memory is never capped. Its cache holds the models jobs are using,
and a limit would make it reload them. Instead:

- **Reclaim.** When the head of the queue doesn't fit, a service has no
  running job, and the service's own idle probe says it is idle, the daemon
  runs the service's reclaim action and checks the head again. For ComfyUI
  the probe is `GET /queue` with nothing running or pending, and the action is
  `POST /free {"unload_models": true, "free_memory": true}`. The probe matters
  because ComfyUI is also used from outside ASM. Reclaim is tried for the head
  only, with a cooldown, so a job's models aren't unloaded just before a
  similar job needs them.
- **Overrun.** A service job over its reservation gets the room if there is
  some. If there is none, the service isn't frozen: the owning session is
  told, and nothing new is admitted. If available memory then falls under
  `floor` (default 3 GB), the daemon cancels the job's own prompts and the
  job ends as `killed`. `render_queue.py` does the same for itself.
- **Cancelling touches only the job's prompts.** For ComfyUI:
  `POST /interrupt {"prompt_id": …}`, which interrupts only when that prompt
  is the one running, and `POST /queue {"delete": […]}` for its pending
  ones. Both are in the ComfyUI version on this host. `POST /interrupt` with
  no id stops whatever is running, including someone else's render, and is
  never sent. A job that didn't pass the client id can't be told apart, so
  it is never cancelled by the daemon: its session is told, and the user is
  too.

### Restarting a service

Restarting ComfyUI is sometimes needed (new nodes, an update, a hang). A
shared service is never stopped directly. The restart goes through the
queue, and the daemon does it itself:

```text
asm-daemon job service restart comfyui
```

- **The caller doesn't name a unit.** The daemon takes the systemd unit and
  the probe from that instance's own entry in the configuration, so the
  instance that is reserved and the instance that is restarted can't differ.
- **Several instances.** Where a service has more than one (a ComfyUI per
  GPU), the command must name one, such as `comfyui@big`, and is refused
  otherwise. With A rendering and B idle, a restart of A waits for A,
  however free B is.
- **Maintenance jobs.** Work that needs the service kept free while it runs,
  such as installing nodes before the restart, is a maintenance job on a
  named instance: `job run --service comfyui@big --maintenance -- <command>`.
- **When it is granted.** When no job holds that instance and its own queue
  is empty, so it waits for other people's renders. While it runs, nothing
  is admitted to that instance. The user can force one from the Jobs view;
  an agent can't.
- **The restart is expected.** The service's invocation id changes during a
  maintenance job, and that isn't reported as a restart under a job.
- **One that is down is started.** ComfyUI here is a transient unit, which
  systemd forgets when it ends, so its name doesn't bring it back: after the
  kernel killed it, nothing in the queue could. The instance's entry can say
  how, as `start = "…/comfyctl.sh start"`. The daemon runs that command and then
  looks for the unit, so a command that starts something else is an error.
  Without `start` systemd is asked to start the unit by name.
- **Several may see it down at once.** The one that comes second would stop what
  the first has started, and a render in it. A restart asked for while the
  service was down is therefore only a start: it does nothing if the service
  runs by the time its turn comes. The queue never starts one unasked: what
  killed it may still be there.
- **The slot is held until the new instance answers.** The job isn't over
  when `systemctl` returns. The daemon waits until the service's idle probe
  answers again, and only then admits the next job.

**One gap stays open.** The queue keeps its own jobs out, but ComfyUI still
takes prompts sent to it directly. Someone can submit one after the daemon
has seen the queue empty and before the restart runs, and that prompt is
lost. The daemon reads the queue again immediately before it lets the
command start, which narrows the gap to well under a second and doesn't
close it. Closing it means ComfyUI accepting work only through ASM. A service
entry can therefore say `maintenance = "user"`, and then every restart waits
for the user's confirmation in the Jobs view.

### Configuration

Services are set up in `jobs.toml`, in the user's configuration directory
([`setup.md`](setup.md#services)). Everything else about the queue is an
environment variable of the daemon.

```toml
[service.comfyui]
kind = "comfyui"                     # how it is spoken to; the only kind so far
unit = "comfyui-headless.service"    # its systemd user unit
url = "http://127.0.0.1:8188"
start = "…/comfyctl.sh start"        # for a unit that systemd can't start by name
gpu = "GPU-…"                        # only on a host with several GPUs
maintenance = "agents"               # or "user": taking it out of use waits for the user
# unknown_release = "10m"            # give up a prompt that never turned up after this long
```

## Whose work it is

A session must be able to tell its own work from everyone else's before it
stops anything. Without the queue it can't: an agent that wants memory back
sees a large process or a busy ComfyUI and has no way to learn that another
session's render is in it. One session's notes record a helper script whose
`--restart` kills other sessions' backends and restarts ComfyUI as well.

**The daemon keeps the record, not the agent.** Ownership is written down
when the job is submitted, from the session's token. It doesn't depend on the
agent remembering what it started. It survives the agent's context being
summarised, the CLI exiting, and the job detaching from its shell, because
the job is its cgroup.

**What a session can ask.**

| Command | Answers |
| --- | --- |
| `job list --mine` | my jobs: id, name, command, state, since when, the processes in each, and for a service job its prompts in the service |
| `job who <pid>` | whose a process is: the job and its owning session; or "the shared service comfyui, now running job 41 of claude (1b0912f8)"; or the session whose process tree it is in; or the systemd unit it runs in, when that isn't ASM's; or the session that probably started it; or "owner unknown" |
| `job service [name]` | a service's state: which job holds it and whose, what is waiting, work in it from outside ASM, when it was last started |

A job also starts with `ASM_JOB_ID` in its environment, so a tool can name
the job it is running in.

**How `job who` decides.** It reads the process's cgroup. For a job that is
exact, whatever the process's parentage. For a process outside every job it
follows the parent chain to a session. That fails for a process that has
detached, such as a backend a session started in the background. Such a
process usually still has its session's environment, so the answer is
"probably started by claude (1b0912f8)". The word matters: an environment can be
passed on, and ASM's own daemon and holder have that of whichever session
restarted them, so for those two it isn't used. With nothing to go by the
answer is "owner unknown", never "nobody's", and the agents are told to leave
an unknown process alone.
Where sessions have cgroups of their own the answer is exact, because a process
that detached is still in its session's
([Unqueued work](#unqueued-work-and-limits-per-session)).

**Stopping only what is yours.**

- `job cancel <id>` is the one way a session stops a job, and it works on
  the session's own jobs only.
- It kills the processes in that job's cgroup and nothing outside it.
- For a service job it removes that job's prompts and leaves the service and
  everyone else's prompts alone.
- A shared service is restarted only through the queue
  ([Restarting a service](#restarting-a-service)).

**What the agents are told.** Never stop, restart or interrupt a shared
service, and never kill a process you didn't start, even to free memory,
because freeing memory is the queue's work. `job list --mine` shows what is
yours, `job who <pid>` says whose a process is, and `job cancel` stops yours.

**It isn't enforced.** Every session runs as the same user, so nothing stops
an agent from running `systemctl --user restart`, sending ComfyUI a bare
interrupt, or killing a process. The daemon can see that it happened:

- systemd gives a service a new invocation id each time it starts. If that
  changes while a job holds the service, the job ends as `failed` with
  "comfyui was restarted under this job", and its session and the user are
  told. Without this the owner would wait for a render that no longer
  exists.
- The same when a job's prompt disappears from the service's queue without
  finishing, or a job's processes are killed by a signal the daemon didn't
  send.

The daemon can't see who did it. Making it impossible needs the service to
run as another user, or a proxy in front of it that refuses the dangerous
requests. Neither is planned.

## How sessions reach it

By the path the forum uses ([`workspace-forum.md`](workspace-forum.md)):
variables in the session's environment, a note in the agent's instructions,
a CLI, and notices. The queue differs from the forum in one way: it is for
every session, not only those in a registered workspace.

### What a session is given when it starts

- **Environment and token.** `ASM_DAEMON_URL`, `ASM_SESSION_ID` and
  `ASM_AGENT_TOKEN`, from `SessionManager::agent_access`. Every process the
  session starts inherits them, so `job run` knows which session is asking
  without being told.
- **Routes.** `/api/agent/jobs…` take an agent token, and the token's session
  owns the job. A caller outside every session (the user's own shell, a timer)
  uses `/api/jobs…` under loopback trust and owns its jobs as `user`.
- **A note in the agent's instructions.** ASM adds a note to each agent it
  launches, about its branch and its forum
  (`session_manager/workspace_instructions.rs`). The queue adds a paragraph
  to that note. Nothing is written into the repository. How the note gets in
  depends on the agent:

  | Agent | How the note is passed |
  | --- | --- |
  | claude, pi | `--append-system-prompt`, joined to one the launch already has |
  | codex | `-c developer_instructions=…` |
  | opencode | an instruction file outside the worktree, named in its inline config |
  | agy | an `AGENTS.md` in a folder of its own, added with `--add-dir` |

  A shell session, or an agent of another kind, gets the variables and the
  CLI and no note.

What the daemon's launch path has to change for this:

| Where | As it is | With the queue |
| --- | --- | --- |
| `SessionManager::agent_access` | gives the variables to workspace sessions only | gives them to every session; the forum note stays workspace-only |
| `workspace_instructions::apply` | adds no note to a session with neither a branch nor a forum | every agent in the table above gets one |
| `session_manager/agent_claim.rs` | refuses a token to a session outside a workspace | doesn't, for job routes |

### The note

The paragraph is short, because every session carries it for its whole life
whether or not it ever runs a heavy job:

> Job queue: this machine's memory and GPU are shared with other sessions,
> and work that doesn't fit gets processes killed. Run work that keeps a CPU
> busy for longer than half a minute, may use more than about 4 GB of RAM, or
> uses any GPU memory through `<daemon exe> job run --ram <peak>
> [--vram <peak>] [--cpus <n>] -- <command>`. Servers that stand ready,
> downloads and waiting don't count. What counts is all you have running at
> once, and a loop as a whole: put the loop into a script and run that as one
> job. A job waits until it fits, then runs. One of up to 4 GB and 4 CPUs
> without a GPU doesn't wait in line: each session can have one such job
> running at a time, and it starts at once unless memory is nearly out. So
> don't split or shrink work to keep it out of the queue. Start a job in the
> background, because the wait can outlast a tool timeout. Where you do such
> work again and again, put `<daemon exe> job run` into its script, so that
> it queues by itself. What this session runs outside the queue may hold
> 12 GB of RAM together, and the Docker containers it starts there as much
> again; past that the kernel kills one of its processes. Before your first
> job read `<daemon exe> job help`. Never stop, restart or interrupt a
> shared service, and never kill a process you didn't start, even to free
> memory: other sessions' work is in them. `<daemon exe> job who <pid>` says
> whose a process is; leave it alone when the answer is another session or
> "owner unknown".

With services in the queue, a few sentences on those follow.

**Why it says more than the 4 GB** (since 2026-12-30). In the first 35 hours in
which the [share](#the-share-of-the-queue) was measured, 69 % of the CPU time and
86 % of the RAM of agents' work went through the queue, not counting the largest
job. Four sessions had used four fifths of the CPU time beside it:

- They weighed each process alone. The usual case was four to ten at once, of 1
  to 2.5 GB each.
- Nothing asked for CPUs, so a session that used 8.6 core hours with little memory
  broke no rule.
- A promise to use the queue from then on didn't last a day in one session. In
  another the start script got `job run` in it, and the share of its CPU time
  went from 73 % to 91 %. That is one case, but it costs nothing to ask for.
- Small jobs don't wait long: of those without a GPU that took under 2 minutes
  and 8 GB, 76 % started within 2 s, and 14 % waited for more than 30 s.

**Why no size is free of it** (since the change after that, on the same day). That
note let work of up to 4 CPUs run outside. Ten hours later the share of the CPU time
was down to 58 %, because sessions made their work that small whenever the line was
long ([Small jobs](#small-jobs)). A size that is exempt is a size to aim for. So the
only thing left to weigh is whether it takes longer than half a minute, and what is
small starts at once.

- A share isn't comparable from day to day by itself: of the 86 % of the day before,
  one job was 130 CPU hours, and without it that day had 64 %.
- Shrinking work to fit went wrong, too: one step was taken for 3.4 GB and held
  9.7. In a job that is seen and stopped at its size.

A hard limit on CPUs outside the queue isn't planned: the sessions kept to about 4
as it was, so it would have changed nothing, and jobs were hardly ever short of CPUs.

- **`<daemon exe>`** is the path of the daemon that started the session, as
  in the forum note. A dev daemon's session calls its own daemon, which
  forwards to the queue's owner
  ([below](#daemon-restarts-and-more-than-one-daemon)).
- **`job help` holds the rest**, for the sessions that need it: declare the
  peak and not the average; `--cpus`, `--name`, `--gpu exclusive`; use the
  figure the last run reported and correct it where it is written down;
  watch for `ASM_JOB_STOP_FILE`, save, create `ASM_JOB_SAVED_FILE`, exit,
  and say so with `--resumable`; give a service's total size at the peak;
  give a `--ttl` and answer the review when it runs out; lower the priority
  of work that can wait; `job list --mine`, `job keep <id>`,
  `job cancel <id>`, `job service restart <name>`.
- **The note and the help name only what the daemon can do.** Both are put
  together from the daemon's capabilities. The sentence about services is
  there only when the daemon handles services and one is configured, and the
  part of the help about saving only when stops are built. An agent is never
  told to pass an option the daemon would refuse, or to send ComfyUI work
  through a queue that would count only the small submitting client.
- **The note has a version,** which changes when a capability adds to it or the
  rules change. It says which rules an agent knows, and whether it knows of
  services.

### Agents that are already running

An agent's instructions are fixed when it starts, and a process the holder
keeps alive stays as it was started. About fifteen sessions will be running
when the queue first comes on, and again each time the note gains a
capability.

- **The variables.** A process without a token asks for one by its pid, as
  it does for the forum (`session_manager/agent_claim.rs`).
- **The note, once.** When such an agent is next idle, ASM types the
  paragraph into it as a prompt, under the checks that decide when a forum
  prompt may be typed (`session_manager/forum_prompt.rs`). Shell sessions
  aren't prompted. A prompt is part of the conversation, so the agent can
  lose it when its context is summarised.
- **Once means once per version.** A session's record keeps two versions of
  the note: the one its launch carried, and the one last typed into it. An
  agent is prompted when both are older than the current note. A daemon
  restart therefore doesn't prompt an agent again, and a note that gains a
  capability reaches each running agent one more time.
- **Other rules alone wait for the user.** An agent that knows the older rules is
  told the new ones after the next line the user submits to it. Reading them
  takes a turn with the whole conversation in it, which a session that nobody
  works in needn't spend.
- **The note, for good.** A relaunch builds the agent's command line again,
  and the note with it. After a host restart, or when the user restarts a
  session, it is in the instructions.
- **Until then** every notice about a job names the command to use, and the
  reminder for unqueued work
  ([Unqueued work](#unqueued-work-and-limits-per-session)) reaches sessions
  that never took the note in.

### What a session is told afterwards

- **On the job's own output.** `job run` prints the daemon's notices on
  stderr: waiting and for what, started, extended, paused, the user moved or
  stopped it, and at the end declared against measured. An agent reads them
  where it reads the job's output. For a background job that is when it
  next looks.
- **Typed into the session**, when it has to act and may not be looking:
  its job is due for review, is paused for lack of room, is about to be
  stopped, was stopped, or left a prompt unconfirmed. Typed when the agent is idle, as forum
  prompts are, and each notice once.
- **In the Jobs view**, for the user.

### What this doesn't do

- **It doesn't force anything.** The note is guidance. A command run without
  `job run` runs. The queue still counts its memory, because free memory is
  measured, and the session is reminded.
- **Sub-agents aren't checked.** A sub-agent's commands inherit the
  variables, so `job run` works from one. Whether each agent passes ASM's
  note on to its sub-agents hasn't been tested.

### The CLI

`asm-daemon job`, next to `asm-daemon forum`:

| Command | Does |
| --- | --- |
| `run [--ram S] [--vram S] [--gpus N] [--gpu-device NAME] [--cpus N] [--gpu shared\|exclusive] [--service X] [--name N] [--why T] [--priority N] [--max-wait D] [--rerun] [--resumable] [--resume-with CMD] [--stop-by file\|signal] [--on-stop CMD] [--on-stop-ram S] [--stop-grace D] [--ttl D] [--detach] [--as-declared] [--guess] [--maintenance] [--for SESSION] -- <command>` | queue, run, and report on a job |
| `help` | what the note leaves out: sizes, saving when asked to stop, services |
| `list [--mine]` | running, paused and queued jobs: owner, declared, measured, and what each queued job waits for |
| `who <pid>` | which job and session a process belongs to, also one in a container |
| `prompt-id` | inside a service job: a new prompt id, recorded against the job before it is used |
| `service [name]` | a service's state and who holds it |
| `service restart <instance>` | restart a service when nobody's work is in it, or start one that is down |
| `show <id>` | one job in full |
| `cancel [--requeue [--ram S] [--vram S]] [--now] <id>` | cancel a queued job, or stop a running one after asking it to save (own jobs only, for an agent). `--requeue`: it runs again later, with that much |
| `keep [--ttl D] [--ram S] [--vram S] <id>` | answer a review: the job is still needed, for another TTL, and with a smaller reservation if one is given (own jobs only, for an agent) |
| `rerun <id>` | queue a stopped job again from the start (own jobs only, for an agent) |
| `history [--name N]` | past jobs: declared against measured peak, and the request it suggests |
| `start <id> -- <command>` | internal: run inside the job's scope by `job run`, to redeem the grant |

The user's shell has further commands
([Who may do what](#who-may-do-what)).

### The sessions' lock

The lock and the queue can't each cover half of the work. A training run
admitted by the queue and a render that only takes the lock would no longer
exclude each other, and the queue would know nothing of how far the render
will take ComfyUI.

- **Until ComfyUI is set up as a service,** every script that takes the lock
  keeps taking it, and may run its command through `job run` inside the lock.
  The queue then adds the job's cgroup, its ceiling, its measured peak and its
  owner, and it orders the work the lock never covered, such as builds.
- **When it is,** the lock is retired for all of its users in one step. `gpu_turn.sh` turns into `asm-daemon job run`, and
  `render_queue.py` drops its lock and its memory arithmetic. A script that
  restarts a shared service calls `job service restart`. Those changes
  belong to their own repositories.
- **A script wrapped twice** is covered by the rule for a job inside a job
  ([How a job runs](#how-a-job-runs)): an agent can wrap a script in
  `job run` while the script's own wrapper submits another.

## Daemon restarts, and more than one daemon

The daemon restarts freely, so the queue has to survive that:

- **Running jobs** are untouched. Their cgroups belong to the user's systemd
  manager ([when that dies](#when-the-users-systemd-manager-dies), they
  don't survive). The new daemon finds the `asm-job-*.scope` units, matches them to
  the `jobs` rows, and resumes watching. A job that hit its soft limit while
  the daemon was away is slowed there, keeps creeping up, and is killed if
  it reaches its hard ceiling before the daemon returns. The machine stays
  safe either way, because the ceiling is what admission counted.
- **Queued jobs** keep their place. The row keeps the time it was queued, and
  the CLI reconnects with backoff.
- **A new `job run` while the daemon is down** retries until `--max-wait`. It
  never runs the job unqueued.

**One daemon owns the host's queue.** A per-worktree dev stack runs a second
daemon on the same host, and two queues admitting against the same memory
would each ignore the other's owed growth. The owner holds an exclusive lock
on `$XDG_RUNTIME_DIR/asm/jobs.owner` (mode 0600) for as long as it runs, and
writes its URL and a secret there. A daemon that isn't the owner keeps no
queue of its own.

**The CLI always talks to its session's own daemon.** A session can't talk
to the owner directly: its agent token is known only to the daemon that
started it (`auth.rs` looks the token up in that daemon's own database), and
the owner couldn't type a notice into a session it doesn't run.

- **The session's daemon authenticates and forwards.** It checks the token as
  for the forum, then passes the request to the owner with the secret from
  the file, its own node id, and the session's id and label. The owner
  trusts those from a caller that holds the secret.
- **Notices come back the same way.** The session's daemon keeps a stream
  open to the owner for its sessions' jobs, relays each notice to the CLI,
  and types the prompts into the session itself.
- **"Own jobs only"** is enforced by the session's daemon, which knows who is
  asking.
- **A dev daemon's client** reaches the owner through its own daemon, as
  sessions do.

**A change of owner.**

- **The records are the host's.** When the owner exits, the lock is released
  and another daemon takes it. The queue's records aren't in any daemon's
  own database. They are in one journal for the host,
  `$XDG_STATE_HOME/asm/jobs.sqlite3`, which only the lock holder opens. So
  the next owner has everything the last one knew.
- **A grant is written before it is answered.** If it weren't, the owner
  could grant job A and exit before A's CLI had created its cgroup. The next
  owner would see no cgroup and no record and give the same memory to B,
  while A's CLI, which already has its answer, starts anyway. With the grant
  in the journal first, the next owner counts A in full, as granted and not
  yet started, until A's scope redeems the grant or a short time limit
  passes. A grant that has timed out can no longer be redeemed, so its
  command can't start late ([How a job runs](#how-a-job-runs)).
- **Reconcile first.** A new owner matches the journal against the
  `asm-job-*` scopes that exist before it admits anything. It kills the
  helper scopes of attempts that are over and carries on any stop that was
  in progress. A CLI that reconnects names its job by the same id.

## When the user's systemd manager dies

Every job's cgroup sits under the user's systemd manager
(`user@1000.service`), the only place where a program without root can make
cgroups with limits. When the manager dies, systemd kills everything left in
its cgroup, every job included, and no job can get a cgroup until it runs
again.

**It happens.** On the development host it died on 2026-12-22 at 10:46, on
2026-12-25 at 19:42 and on 2026-12-26 at 00:01, each time while the machine
was short of memory. The first two times it was down for over four hours,
and nothing told the user. The third time it had been running again for nine
minutes. The sessions and the holder lived through all three, because they
are in the login session's cgroup
([check](#checked-on-the-development-host)).

**Why it goes so early.** When memory runs out, the kernel kills the process
with the highest score: its size plus an adjustment. systemd gives the
manager and its services an adjustment, and sessions have none. On this host
it is worth:

| Process | Adjustment | Counts as if it held, on top of its own size |
| --- | --- | --- |
| a session's process, the holder, the ASM daemon | 0 | nothing |
| the user's systemd manager | 100 | 9 GB |
| a user service | 200 | 19 GB |

A service of 5 MB is therefore killed before a session's 15 GB training run,
and once the services are gone, the manager is killed before any process
under 9 GB. What used the memory often survives.

### Making the manager survive

This is host set-up, done once as root. ASM can't do it. It has been in place
on the development host since 2026-12-26
([check](#checked-on-the-development-host)).

```ini
# /etc/systemd/system/user@.service.d/asm.conf      (root)
[Service]
OOMScoreAdjust=-900
Restart=on-failure
RestartSec=1

# ~/.config/systemd/user.conf
[Manager]
DefaultOOMScoreAdjust=0
```

- **The first part** makes the manager one of the last processes to be
  killed, and starts it again if it dies anyway.
- **The second part is needed with it.** A service's adjustment is the
  manager's plus 100 by default, so the services would become nearly
  unkillable as well. At 0 the kernel goes by size among services, jobs and
  sessions alike.
- **ASM checks it.** The adjustment and the restart setting can be read
  without root. While the manager is unprotected, the Jobs view and
  `job list` say so and point to the set-up step.
- **It doesn't prevent running out of memory.** Admission does that for
  queued work, and the limit over all sessions does it for the rest
  ([Unqueued work](#unqueued-work-and-limits-per-session)).

### What the queue does when it is gone

**How the owner knows.** It asks the *system* manager for the state of
`user@<uid>.service` and its invocation id, which is new at every start.
That works while the user's manager is down. It asks before each grant and
every few seconds while jobs run, and the journal keeps the id each job
started under.

**Running jobs are lost, and are reported as lost.** A job is normally over
when its cgroup is empty. Read that way, a job killed with the manager would
look finished. So:

- A job ends as `done` only when its command is known to have exited with
  success.
- A job whose manager is gone, or has another invocation id by now, ends as
  `failed` with the reason "the user's systemd manager was killed". A reboot
  of the host is the same case.
- Its reservation is released when its cgroup is gone, not when the manager
  is. Its processes can hold their memory for a moment longer.
- An open review of the job is closed. A stop in progress ends with the last
  checkpoint the job confirmed.
- Each session is told once, with all the jobs it lost, the last confirmed
  checkpoint of each, and that the jobs weren't at fault.

**Whether a lost job runs again** follows the rule for a job the daemon
stopped ([Whether it runs again](#whether-it-runs-again)), with the
reservation it had. The daemon does it once. A job lost a second time waits
for its owner's decision, so that a job which is itself the cause can't bring
the machine down over and over.

**Queued jobs keep their place, and nothing starts.** A job that was granted
and couldn't get its cgroup goes back to its place. The CLI says what the
queue waits for, and that running the command directly isn't the way out.
`--max-wait` goes on counting.

**The user is told at once.** The Jobs button shows the attention mark, and
"Needs you" says since when the manager is down, which jobs were lost, and
what starts it: `sudo systemctl start user@1000.service`. With the set-up
above it comes back by itself within seconds.

**When it is back,** the owner sees the new invocation id, settles the jobs
of the old one, and starts from the head of the queue by the usual rule.

**A service run by the user's manager** (ComfyUI, when it is a user unit)
dies with it. Its job is lost like any other, and no job is given the
service until its idle probe answers again.

**Why not go on without cgroups?** The queue could fall back to degraded
mode ([Other platforms](#other-platforms)) until the manager is back. It
would then run jobs without a hard ceiling right after the machine ran out
of memory. Holding the queue is safer, and it is slower to recover if nobody
sees the notice.

### Sessions must not depend on it unprotected

JOBS-3 gives the sessions cgroups of their own, and those are under the same
manager. The sessions that outlived it three times on the development host
would then have died with it, all at once. A restart of the manager doesn't
bring them back.

So ASM moves sessions into such cgroups only on a host where the manager is
protected as above. Otherwise they stay in the login
session's cgroup. The same goes for a packaged ASM that starts the holder
with `systemd-run --user --scope` (MVP-PKG).

## Storage and API

**The journal.** One SQLite file for the host
(`$XDG_STATE_HOME/asm/jobs.sqlite3`), separate from every daemon's own
database and opened only by the queue's owner. Everything a new owner needs
is in it, not only in memory.

| Kept for each job | Fields |
| --- | --- |
| Identity | id (a UUID, so ids from different hosts never clash), the daemon the job came through (its node id), owner session id and frozen label, name, why, command, cwd |
| Request | declared RAM, GPU memory and CPUs, priority, how it is asked to stop, `--rerun`, `--resumable`, `--resume-with` |
| Course | state, queued / granted / started / ended times, when the command itself exited, exit code, systemd unit, the invocation id of the systemd manager it started under, attempt number, whether it was lost with that manager before |
| Review | the TTL and when it runs out, an open review with its causes and whether it was typed into the session, how often the job was kept, the job it gave way to |
| Reservation | the current reservation and ceiling after any extension, whether the reservation is suspended while the job is swapped out |
| GPUs | the GPUs the job was given, by UUID, and whether it shares them |
| Service | the service and instance it is bound to, its client id, the ids of the prompts it has submitted |
| Pause | whether it is paused, and why: waiting for room, or by the user |
| Stop | a stop in progress with its deadline, the room lent, each step as intended and as done, and whether another attempt follows |
| Checkpoint | the time of the latest confirmed checkpoint, kept across attempts |
| Result | peak RAM and peak GPU memory |

- **A `job_events` table** in the journal records each action taken by the
  user.
- **Rebuilt, not stored:** measured use, read again from the cgroups and the
  driver.
- **The daemon's own database** gains two fields on a session's row: the
  version of the note its launch carried and the version last typed into it.

**Client routes.**

| Route | For |
| --- | --- |
| `GET /api/jobs` | the queue, the host's gauges, its capacity and its node id |
| `GET /api/jobs/fit` | "would this fit": `now`, `later` with what is short, or `never` |
| `POST /api/jobs/:id/cancel`, `…/keep`, `…/priority`, `…/move`, `…/hold`, `…/release`, `…/start`, `…/pause`, `…/resume`, `…/extend`, `…/swap-out`, `…/stop` | the user's actions on one job ([The Jobs view](#the-jobs-view)) |
| `POST /api/jobs/hold-all`, `…/order/reset` | the user's actions on the queue |
| `POST /api/jobs/stuck/resolve` | the user's choice when the queue is stuck |

`/api/events` gains a `{"t":"jobs"}` hint, on the same terms as
`{"t":"sessions"}`.

**Probing the host** goes through one trait: available memory, GPU free and
per-process use, cgroup read / write / freeze. The admission and overrun
logic is tested against a fake of it. An integration test runs a real scope
with megabyte-sized limits, as the checks on the development host did.

## The Jobs view

The queue decides by rule. The user needs a place to see what it decided and
to overrule it: change the order, start or hold a job, and choose the way
out when jobs are stuck. That place is a **Jobs** view in the web client.

**Where.** One Jobs button beside Deck, Connections and Config
(`HostButtons.tsx`): in the top bar on the desktop, in the header of the session
list on a phone. It shows how many jobs run and wait on all connected hosts
together, and an attention mark when one of the queues needs the user. It opens
a dialog on the desktop and a full-screen sheet on a phone, as the forum and
usage dialogs do.

**Which host.** The view shows one host's queue, and a picker beside its title
changes to another's. It lists the connected hosts that have a queue, with what
runs, waits and needs the user in each. The view opens on a host that needs the
user, or else on the one that was looked at last. "Show" on a notice and the
badge on a session's row open it on theirs.

**Two tabs.** It opens with **Queue**, which is what the rest of this section is
about. **Metrics** has [the share of the queue](#the-share-of-the-queue) and
nothing else, and is only asked for while it is open. While it is, "Needs you"
stands on the Queue tab when something in there waits for the user.

**What the queue's tab shows**, top to bottom:

1. **Gauges.** A RAM bar split into: held by jobs, owed to jobs, used outside
   the queue, the reserve, free. A bar for each GPU's memory, split the same
   way. CPUs asked for out of those the queue hands out.
2. **Needs you.** Shown only when something waits for the user: the user's
   systemd manager is down, a stuck queue, a job blocked by memory held outside the queue, a review that
   nobody has answered, a service job whose client is gone with a prompt
   unconfirmed, and a restart that needs confirming.

   The same is said outside the view, since nobody has it open all day:

   - A notice pops up over whatever is open, on a phone too, and says which job
     and what about. "Show" opens the view, "Later" puts it off until something
     new comes up.
   - The session whose job it is shows "needs you" on its row, and "blocked"
     unless its agent is at work.
   - The browser tab blinks in the background, as for a blocked session.

   The row and the Jobs button stay marked after "Later". None of this changes
   the session's own attention state: its agent isn't at a prompt, and stopping
   it or typing into it is as safe as before.
3. **Running.** Each job with its owning session (a click opens the
   session), name, why, command, how long it has run, and a bar of what it
   holds against its reservation and its ceiling, when its TTL runs out and
   how often it was kept. A paused job says what it waits for. A service job
   lists its prompts.
4. **Waiting**, in the order the jobs will start. Each with its place, owner,
   what it asks for, how long it has waited, and the reason in words: "short
   of 6 GB of GPU memory, held by job 41".
5. **Services.** For each: who holds it, work in it from outside ASM, its
   size now, when it was started.
6. **Ended lately.** Outcome, and measured peak against declared.

**What the user can do.**

| On | Action | Effect |
| --- | --- | --- |
| A waiting job | Move up, move down, move to the front (drag on the desktop) | sets the order |
| | Start now | starts it out of turn and lets it use the reserve, after a confirmation that shows the numbers; never memory another job is owed |
| | Hold, release | a held job keeps its place and isn't started |
| | Priority | raise or lower |
| | Cancel | removes it |
| A running job | Pause, resume | freezes and thaws its cgroup; it keeps its memory. Not offered for a service job |
| | Keep | answers its review: a new TTL, and a smaller reservation if the user gives one |
| | Give room | raises its reservation by an amount, out of free memory or the reserve |
| | Swap out | moves a paused job's memory to swap, when the host has swap. Not offered for a service job |
| | Stop | asks the job to save, waits, then kills its processes. The job doesn't run again; "Stop and queue again" makes it. "Stop now" skips the wait. For a service job, removes its prompts |
| | Release | for a service job whose client is gone: gives up its slot and reservation, after stating the risk |
| The queue | Hold all, release all | nothing new starts; running jobs go on |
| | Automatic order | drops every placement the user made |
| A service | Free its cache | runs the reclaim action now, when the service is idle |
| | Confirm or force a restart | for a maintenance job that waits for the user |

### Order set by hand

- A job the user has placed comes before every job that hasn't been placed,
  and placed jobs keep the order the user gave them.
- Dragging a job to a place also fixes the jobs above it, so the list the
  user sees is the list they get.
- Jobs that arrive later go behind, by the automatic order.
- Order alone doesn't decide who starts, because a job further back may
  start when it fits (backfill). A job the user moved to the front is
  therefore treated like one that has waited past the head wait limit: from
  that moment nothing starts that would delay it. Behind another such job that
  goes for those that can run beside it ([Order](#order)).

### Start now

Start now is for when the user knows better than the rule. It overrules two
things: the order, and the reserve. Nothing else.

- **The job's ceiling must still fit** into measured free memory less
  everything running jobs are owed. Memory owed to a running job isn't the
  user's to give away: that job can grow to its ceiling by itself, faster
  than the daemon can stop it, and then both jobs are inside their limits
  and the host is out of memory.
- **These stay as they are too:** GPU memory that jobs are owed, a GPU held
  exclusively, and a service's slot.
- **The confirmation says what it costs** ("takes 6 GB of the 8 GB
  reserve"). The check is made again when the user confirms, in the same
  step that admits the job.
- **When it doesn't fit,** the button says what is short and offers the
  actions that would make room.

### A pause by the user

A pause by the user is not a pause for room. The journal records why a job
is paused, and the two kinds are kept apart:

- A job the user paused is resumed only by the user. The rule that thaws a
  job when room appears doesn't touch it.
- A job the user paused is never picked to be stopped, and it doesn't make
  the queue stuck. If one job waits for room while another is paused by the
  user, nothing is stopped: the view says "A waits for room; B is paused by
  you and holds 20 GB".
- Pause and Swap out aren't offered for a service job. Freezing its client
  would stop nothing, because the work runs in the service.

### When the queue is stuck

Every running job is paused because it waits for room, and nothing is left
to end ([A pause doesn't give memory back](#a-pause-doesnt-give-memory-back)).
The Jobs button shows the attention mark, and the view opens on a panel that
lists the paused jobs side by side:

| Shown for each job | Why it matters |
| --- | --- |
| What it holds, and what it declared | how wrong the declaration was |
| How long it has run | the work lost if it is stopped |
| Whether it saves when asked and resumes (`--resumable`), or reruns from the start (`--rerun`) | what stopping it costs |
| Its owner, name and command | whose it is |
| Whether the daemon would pick it | what happens with no answer |

And for each choice, what follows from it, worked out before the user
picks:

- **Stop this job.** "Frees 20 GB. Job A can then grow to 47 GB."
- **Swap this job out** (with swap). "Moves 20 GB to disk, about a minute.
  No work lost."
- **Give this job the reserve.** "A gets 8 GB more. The desktop has no
  margin until A ends." Offered only when the reserve is all that is
  missing.
- **Free a service's cache.** "ComfyUI is idle and holds 41 GB."

**One decision per stuck state.** Two clients can have the panel open, and
the time limit of `on_stuck` can run out while the user is confirming. With
no guard, "stop A" from one client and "stop B" from another would stop
both, when one was enough.

- Each stuck state has a number. A choice is sent with that number and the
  job it names.
- The daemon checks, in the same step in which it acts, that the number is
  still current and the job still eligible, and takes one action.
- A choice made on an older state does nothing: the client is told it was
  already resolved and shows the new state.

### Who may do what

- **These actions are the user's.** They are routes under `/api/jobs`, with
  the client's usual authentication. The agent routes don't have them. An
  agent can keep or cancel its own job and nothing else; with more, sessions
  would move themselves to the front.
- **Priority from an agent is capped.** `job run --priority` from a session
  can lower a job below normal. Raising one above normal is done here.
- **The user's shell has the same actions**: `asm-daemon job move`, `hold`,
  `release`, `start`, `pause`, `resume`, `extend`, `stop`, refused when
  called with a session's token. `job keep` works on any job from there.
- **The owning session is told.** Each action by the user is written to the
  journal with the time, and the job's CLI prints it: "the user moved this
  job to the front", "the user stopped this job". An agent that only saw
  its job die would start it again.

### Elsewhere in the client

- Session list: a badge on a session with a job, such as `queued 13 GB`,
  `running 13 GB` or `paused`.
- A view across hosts shows one such list per host
  ([Several hosts](#several-hosts)).
- All new strings go through `en.json`.

## Unqueued work, and limits per session

The queue is cooperative. A session that skips it is still counted, because
admission measures free memory, but nothing holds that session back. Two
additions close the gap:

- **Sessions in cgroups.** Each session gets its own scope under
  `asm-sessions.slice`, with a memory limit, and the slice has one for all of
  them ([as built](#as-built)). Without that, every session and the holder share
  the login session's scope (`session-3.scope`). These scopes are under the
  user's systemd manager, so this needs the manager protected first
  ([why](#sessions-must-not-depend-on-it-unprotected)).
- **A nudge.** When a session's unqueued processes pass a threshold (default
  5 GB), ASM tells its agent to use the queue.

A cgroup per session measures and contains; it doesn't allocate.

| It gives | How |
| --- | --- |
| A limit for unqueued work | a memory limit per session, and one limit over all sessions together. Limits per session alone aren't enough: sessions that each stay inside their own limit can still exhaust the machine together |
| A known victim | without it, the kernel picks a victim anywhere on the machine (ComfyUI on 2026-11-25, shells on 2026-12-01). With a limit over all sessions, the victim is inside the session that grew |
| CPU between sessions | a weight per session, so one session's build can't starve the others, and the session the user is looking at can be given more. Job weights then hold against unqueued work too |
| Exact figures | memory per session for the nudge and the UI, exact answers from `job who`, and a clean kill of everything a session started when it ends |

| It can't | Why |
| --- | --- |
| Decide who waits | fixed limits small enough to be safe together are too small to be useful: 15 sessions share about 30 GB once the services are counted, 2 GB each, and one training run needs 13. Limits large enough to be useful add up to more than the machine has. Sharing over time is the queue's work |
| Limit GPU memory | cgroups don't |
| Count work a session sends to a service | ComfyUI's memory is in ComfyUI's cgroup, whichever session asked |

**A full container per session** (its own filesystem and network) adds
nothing for resources beyond the cgroup, and agents need the user's home,
credentials, toolchains, worktrees and the GPU.

**Running sessions can be moved without a restart,** with two limits
([check](#checked-on-the-development-host)): processes not named in the
request stay behind, so the whole tree has to be listed; and memory already
in use stays charged to the old cgroup, so a moved session is under-counted
until it restarts.

### The share of the queue

How much of what agents' sessions use goes through the queue, over time. It says
whether the queue holds anyone to anything, and whether a change to the rules did.

    share = used by their jobs / (used by their jobs + used by them outside the queue)

One share each for CPU (core hours), RAM and GPU memory (GB hours). What was
really used counts, not what was reserved, so a generous `--ram` doesn't raise
it.

| Counts as | What |
| --- | --- |
| Through the queue | What each job uses, with its containers. A job in a service counts the service's total while it has it |
| Outside | What a session's processes use that aren't its agent; the containers it started past the queue; a service that works for somebody without a job |
| Neither | Shell sessions and custom commands, with their jobs, and jobs of the user: only agents are told to use the queue. The agents themselves: what started within 30 s of the session. A service or a container that only stands ready; a container is taken for one once it is 12 hours old. The desktop and the system |

- **RAM outside** is the lesser of what the session's cgroup holds and what its
  processes without the agent's hold. Processes that share memory each count it,
  and the cgroup also has what the agent took.
- **CPU time outside** is the cgroup's, less what the agent's own processes took.
  So a compiler that ran for half a second counts too.
- **Every 30 s**, and jobs at each look of the queue. CPU time is a sum that the
  kernel keeps. RAM and GPU memory are samples: 40 s of them outside the queue
  count as 30 s or as 60 s, which evens out over a day.
- **Only while both can be measured.** Without cgroups of their own
  ([above](#unqueued-work-and-limits-per-session)) a session's work can't be
  told apart, and then jobs don't count either, or the share would be 100 %.
  For the same reason only sessions of the daemon that keeps the queue count.
- **An agent's helpers count as work** when they start later than 30 s after it,
  like an MCP server that is started on first use. They hold little beside real
  work.
- **Shells are written down all the same** and left out when the figures are read
  (`journal::of_agents`), so days counted before they were left out are right too.
  A service that worked for somebody without a job stays in: it can't be told
  whether that was an agent.

`asm-daemon job share [--days N]`, `GET /api/jobs/share?days=N` and the Metrics
tab of the Jobs view show the last 24 hours, each day, and which sessions used
most outside. The sums are kept by hour and session for 90 days, in the table
`shares` of the queue's journal. An older daemon leaves the table alone. A daemon that dies loses up to
a minute of them.

**Over time.** A click on one of the three bars in the Metrics tab opens two
plots below it, for the last day, 7, 14 or 30: the share that went through the
queue, in percent, and what is behind it, as the CPUs that were busy or the GB
that were held on average, through the queue and outside it. A point stands for
an hour, 6 hours, 12 or a day. The range is one for all bars that are open. The
line above the plots tells the whole range, or what is under the pointer, the
finger or the arrow keys.

- `GET /api/jobs/share/hours?since=<ms>` has the sums by the hour, from the one
  that `since` is in. The page adds them up, because the days it shows are those
  of the place where it is read.
- **An hour in which nothing was counted isn't in the answer** (the daemon was
  off, or it was before there was a count), and the lines have a gap there. An
  hour in which agents used nothing is in it with zeros. `first` is the oldest
  hour there is.
- **Hardly any use has no share.** Where less than 0.1 CPUs or 0.5 GB was used
  on average, the share has a gap as well: what stands by in the sessions holds
  some 0.3 GB all night and would draw a line at 0 %.
- The hour that runs is averaged over the part of it that is over, and is left
  out for its first five minutes.

## Several GPUs

The development host has one GPU. With more, each GPU is its own pool of GPU
memory and GPU compute. RAM and CPUs stay one pool for the host. The admission
rule doesn't change; it is applied to each GPU.

**Naming a GPU.** The daemon lists the GPUs with their UUID, model and size.
It identifies them by UUID. An index isn't safe: `nvidia-smi` and CUDA number
the GPUs in different orders unless `CUDA_DEVICE_ORDER=PCI_BUS_ID` is set.
The configuration can give each GPU a short name.

**What a job asks for.**

| Asked with | Meaning |
| --- | --- |
| `--vram 6G` | one GPU, whichever fits |
| `--vram 10G --gpus 2` | two GPUs with 10 GB on each, both at the same moment |
| `--vram 6G --gpu-device big` | that GPU and no other |

**Which GPU a job gets.** Among the GPUs where it fits now:

1. A GPU with no queued job running on it, so that jobs don't share a GPU's
   time while another GPU sits idle.
2. Then the tightest fit: the GPU that is left with the least room. This
   keeps the largest GPU free for the job only it can hold.

Example, a 24 GB and a 12 GB GPU, both idle: a 6 GB job goes to the 12 GB
GPU and a 16 GB job to the 24 GB one. Had the 6 GB job gone to the larger
GPU, the 16 GB job would have had to wait.

An `exclusive` job takes a GPU that no queued job is using and keeps other
queued jobs off it. `gpu_shared_max` counts per GPU.

**Telling the job.** The job starts with `CUDA_VISIBLE_DEVICES` set to the
UUIDs it was given. Inside the job, those are devices 0, 1, … and nothing
else is visible. A job that names a device number of its own (`cuda:1`) must
stop doing so and use the default device.

**It isn't enforced.** A job that sets the variable itself can use any GPU,
and a cgroup can't stop it without root. The driver does report memory per
process and per GPU, so the queue sees it: the memory counts as used on that
GPU, admission stays correct, and the job's session is told that the job is
on a GPU it wasn't given.

**Services.** A service runs on the GPU it was started on, and the queue
doesn't start services. Its entry names that GPU, and its jobs are admitted
against that GPU. A service can have several instances, such as one ComfyUI
per GPU on different ports. `--service comfyui` then takes an instance that
has a free slot and room, and the job finds the address in
`ASM_SERVICE_URL`. The same step would let a service job go to another host.

**Reserve.** Each GPU can have its own. The reserve exists for the desktop,
so it belongs on the GPU that drives the display.

**A request that can never fit.** The check counts the GPUs that could each
hold the request: size less reserve at least `--vram`, and allowed by
`--gpu-device` or by the service's GPU. The job is refused when that count is
below `--gpus`. On a 24 GB and a 12 GB GPU, `--gpus 2 --vram 16G` is refused:
only one GPU can hold 16 GB. The fit query uses the same count.

**Jobs that need several GPUs** are the hardest to start, because jobs for
one GPU keep taking the GPUs one at a time. The head wait limit covers them
as it covers any large job: after the limit, no job starts that would delay
them. A job that needs no GPU still passes.

**Fairness.** A session's share of GPU memory is what it holds on all GPUs,
out of the total of all GPUs.

**A GPU that fails** is dropped from the list. Jobs on it fail by themselves,
and a queued job tied to it by `--gpu-device` is refused with that reason.

**Not covered:** GPUs that aren't NVIDIA's (the host probe is where they
would be added), and dividing one GPU into fixed parts (MPS, MIG).

## Several hosts

A workspace may be shown across several hosts. The queue stays one per host,
and that is what lets it scale: each host decides for itself, so there is no
shared lock and nothing to agree on between hosts.

**Why admission stays on the host.**

- Only the host's own daemon can measure its memory and write its cgroups.
- A host must keep working when the others are unreachable.
- The relay routes bytes without reading the daemon's API
  (`architecture.md`), so there is no central place to put a scheduler.

**Seeing jobs across hosts** needs no new server part. The client holds a
connection to each daemon and merges their session lists; the Jobs view
merges `GET /api/jobs` the same way and labels each job with its host.
Grouping by workspace across hosts waits for a workspace identity that spans
hosts: a workspace id is per daemon, and `repo_identity_id` in
`architecture.md` is planned.

**Choosing a host** is a second question, separate from admission, and this
design doesn't answer it. Three cases, easiest first:

| What is placed | Does it move? | Needs |
| --- | --- | --- |
| A new session | yes, it starts where it is put | Personal Pool Placement (`architecture.md`, planned). The queue gives it better numbers than `memory_available`: free memory minus owed growth and the reserve, the queue's length, GPU size |
| A job for a service | yes, it is an HTTP call | the service on the other host, with the same models; inputs and results over HTTP |
| A command job | no | the worktree at the same state including uncommitted changes, the toolchain, the data, and the results brought back. Clusters solve this with a shared filesystem. Not planned |

Whoever places a job asks each host `GET /api/jobs/fit`, picks one and
submits there. The host's own admission is final: if two askers pick the same
host, one of them queues. Daemons don't call each other (a gateway only
passes bytes on) and have no credentials for each other, so this belongs to
the pool work, not to the stages of the queue.

**What the queue keeps open for it:** job ids are UUIDs and every job
carries its node id; a request that can never fit is refused at once; the fit
query exists; `GET /api/jobs` reports the host's capacity.

A second GPU on the same host is the easy case of the same question: the
job's files are already there ([Several GPUs](#several-gpus)).

Fairness by dominant share is per host. A session's share on one host doesn't
count against it on another.

## Other platforms

The first implementation is Linux with cgroup v2 and a systemd user manager,
with ASM running directly on the host. The development host runs ASM that
way: the daemon and the holder are ordinary processes in the login session,
not containers.

- **Degraded mode** (Linux without a writable cgroup tree or without systemd):
  admission still works. A job's memory is the sum over its process tree, an
  overrun is seen by sampling, and a pause is `SIGSTOP`. There is no slowing at
  the line and no hard ceiling.
- **macOS:** the same degraded mode.
- **Windows:** Job Objects can limit and measure a process tree. Deferred with
  the rest of M5.

**In Docker** (the target in [`deployment.md`](deployment.md), not built). A
container is a cgroup plus namespaces, so the container gives one thing for
free: its memory limit caps all sessions together and protects the rest of
the host. It doesn't stop sessions inside it from killing each other, so the
queue is still needed, and four things change:

- **The budget is the container's limit.** `/proc/meminfo` inside a
  container reports the host's memory, not the limit. "Free now" has to come
  from the container's cgroup (`memory.max` minus `memory.current`).
- **No per-job cgroup by default.** Docker mounts the cgroup tree read-only,
  and the image has no systemd. Per-job cgroups need the container started
  with a writable cgroup tree; the `job run` process then makes the cgroup
  by writing the cgroup filesystem itself. Without it, degraded mode
  applies.
- **Jobs and the queue are in different containers.** Agents run in the
  asmux container, the queue in the daemon container, and the daemon can't
  see the other container's processes or cgroups. Measuring, pausing and
  raising limits has to be done by the `job run` process, which is in the
  right container, on the daemon's instruction. The `asm-daemon` binary must
  also be in the asmux image for the CLI.
- **Services outside the container** (ComfyUI on the host) use memory and
  GPU memory the container can't measure. They would have to move inside, or
  the queue falls back to their declared sizes.

## Existing tools

Looked at on 2026-12-05, from each project's own documentation. None was run.

| Tool | Relation to this design |
| --- | --- |
| [reslock](https://github.com/mo22/reslock) | The closest: `reslock run --ram … --vram … <cmd>`, a priority queue, reservations a holder gives up on request, cleanup when a holder dies. The reservation model here follows it. Its RAM is a fixed budget, not a measurement, and nothing happens when a job overruns. One maintainer. |
| [pinka](https://pypi.org/project/pinka/) | Books each job at its measured peak and keeps a history by job name. The history rule here follows it. Ten days old when checked. |
| [gflow](https://github.com/AndPuQing/gflow) | A Slurm-like batch queue for one machine, with RAM and GPU memory limits. Jobs run detached under its daemon, not inside the session. |
| Slurm, HTCondor | Mature, with cgroup enforcement. They need root and cluster-style setup. |

None measures free memory against unqueued load, frees a shared service's
cache, pauses an overrunning job, or knows which session owns a job. Those are
the parts the incidents came from, and the reservation core itself is small.
So the queue is built into the daemon and not adopted.

## Checked on the development host

2026-12-05, Linux 6.1, systemd 252, cgroup v2, no root. `user@1000.service`
has the `cpu`, `memory` and `pids` controllers delegated.

**Per-job cgroups.**

- `systemd-run --user --scope` works from inside a session and puts the
  command in `user@1000.service/<slice>/<unit>.scope`.
- A scope whose command exited with 7 and left a background process behind:
  the caller got 7 at once, and the scope stayed `active` with that process
  in it. `cpu.stat` showed no CPU used over 5 seconds, and `set-property
  --runtime` lowered `MemoryMax` from 200 MB to 64 MB while it ran.
  `SIGTERM` to the scope ended the process, and the scope was gone. This is
  what a TTL review needs (checked 2026-12-25).
- The command and the process it left had an OOM adjustment of 0, like the
  session that started them.
- Writing `cgroup.freeze` froze the scope, and `systemctl --user set-property
  --runtime` changed its limits.
- The scope's `memory.oom.group` is 0 and its `OOMPolicy` is `stop`.
- `-p CPUWeight=800` set the scope's `cpu.weight` to 800.

**A job in ComfyUI** (2026-12-27, a second instance on a port and in a transient
unit of its own, SDXL at 768 × 768, through a queue of its own).

- A render was followed to its end by its prompt id: 12 steps took 8 s, and the
  service peaked at 1.6 GB of RAM and 6.9 GB of GPU memory. The RAM figure
  leaves out the model file in the page cache, which the kernel can take back.
- After it, idle, ComfyUI kept 6.7 GB of GPU memory. `POST /free` brought that
  to 0.3 GB within a second. Its RAM stayed at 1.9 GB.
- Cancelling a job during a 400-step render ended the job 1.3 s later. A prompt
  from another client, waiting behind it, then ran to its end.
- A job that declared 3 GB of GPU memory ran beside those kept models without a
  complaint.
- `systemctl --user restart` works on a transient unit made with `--collect`:
  same settings, a new invocation id. ComfyUI answered again after about 5 s.

**The soft limit.**

- A process that reached `MemoryHigh=100M` slowed to a near stop at 107 MB.
  Nothing was killed. `memory.events` counted the `high` hits. Four seconds
  later the limit was raised by writing `memory.high`, and the process
  finished at once.
- The soft limit slows a job; it doesn't stop it. A job allocating as fast
  as it could against `MemoryHigh=200M`, after 12 seconds, still rising
  slowly, with nothing killed:

  | Processes | Size against the limit |
  | --- | --- |
  | 1 | 105% |
  | 8 | 108% |
  | 32 | 114% |

  So a 10% margin lasted more than 12 seconds with 8 processes and under 3
  seconds with 32. Only tried at this size.
- A job's file cache is counted in its cgroup. A job that wrote a 300 MB
  file showed `memory.current` at 309 MB with `anon` at 0 and `file` at 300.

**Stopping and saving.**

- A frozen job that was sent `SIGTERM` did nothing. Thawed, with its limit
  raised, it ran its handler, wrote its checkpoint and exited. A frozen job
  can be killed without thawing it.
- The loop in [Confirming a checkpoint](#confirming-a-checkpoint), frozen in
  the middle of a step: limit raised, stop file created, then thawed, with
  no signal. It finished the step, wrote the checkpoint, created the saved
  file and exited 0.4 s later.
- The same loop asked by file *and* by `SIGTERM`: it ended at once with no
  checkpoint. This is why the ways aren't combined.

**GPU.**

- At idle, `nvidia-smi pmon` reported no compute figure for any process on
  the GPU. This is why GPU compute is admitted as shared or exclusive and not
  by percentage.
- With `CUDA_VISIBLE_DEVICES` set to the GPU's UUID, PyTorch saw exactly that
  one device. With an unknown UUID it saw none.
- A user-level cgroup can't keep a process off a GPU. A scope started with
  `DevicePolicy=closed` and only `/dev/null` allowed still opened
  `/dev/nvidia0` and `/dev/nvidiactl`; the setting is ignored without root.
- `nvidia-smi --query-compute-apps` reports each process's memory with the
  UUID of the GPU it is on.

**ComfyUI, from its source on this host.** It accepts a `prompt_id` from the
caller, checks a prompt before it queues it, interrupts by `prompt_id`, and
deletes pending prompts by id.

**Out of memory, 2026-12-22 to 2026-12-26.** Read from the journal, `/proc` and the cgroup
files. The kernel's own log needs root, so which process used the memory
isn't known.

- systemd logged processes killed by the OOM killer on 2026-12-22 at
  10:45, 2026-12-23 at 10:58, and 2026-12-25 at 18:36, 19:21 and 19:42.
- `user@1000.service` failed on 2026-12-25 at 19:42:49, killed by `SIGKILL`,
  19 seconds after its services began to be killed. It has `Restart=no` and
  `KillMode=mixed`. Afterwards its cgroup was gone, with everything in it.
  It ran again from 23:52:49, with an adjustment of 100, a default of 200
  for its services, and still unprotected.
- It was killed again on 2026-12-26 at 00:01:30, by `SIGKILL`. A minute
  before, systemd had logged a process of `dbus.service` killed by the OOM
  killer. Seven minutes later the user's processes held 55 GB of memory of
  their own, and none held much more than 3 GB: eight Blender processes of
  one session had 18 GB together, and several games 17 GB. So the manager,
  counted at 9 GB, was ahead of all of them.
- With the set-up from [Making the manager survive](#making-the-manager-survive)
  in place and the manager started again at 00:09:51: the manager had an
  adjustment of -900 and a score of 67, where a small process has 666. Its
  services, a new service and a new scope all had 0. `Restart=on-failure`
  was in effect. `systemctl daemon-reload` and a start of the manager were
  enough, without a reboot.
- The manager before it logged its last line on 2026-12-22 at 10:46:27,
  while its services were being killed. The next one started at 15:08:39.
- The memory in `user-1000.slice` peaked at 87 GB of the host's 92. The
  slice and the login session's scope have no limit, so it was the whole
  machine that ran out.
- `asmux`, started on 2026-12-20, was still running. It and every other
  process of the user had an adjustment of 0; eleven processes in
  `session-3.scope` had been killed.
- The kernel's score for a small process was 666 with an adjustment of 0,
  733 with 100 and 800 with 200. A session's process of 16 GB had 774: above
  the manager, below its services.
- No systemd unit for ComfyUI was on the host any more. The service entry
  has to be checked against how it is run when services are built.

**Moving running sessions.** `StartTransientUnit` with a list of PIDs moved
two running processes from `session-3.scope` into a new scope with a memory
limit. The new scope reported 0 for memory the processes already held.

**Docker.** In a throwaway container with a 256 MB limit, `/proc/meminfo`
reported the host's 92 GB, `mkdir` under `/sys/fs/cgroup` failed, and the
image had no systemd.

**Not verified.**

| What | State |
| --- | --- |
| `memory.events` waking a poller | the kernel documents a file-modified event; to confirm when overruns are built |
| Swapping a job out through `memory.reclaim` | the file exists on this kernel; it can't be tried until the host has free swap |
| The soft limit's overshoot at gigabyte sizes | only megabyte sizes were tried |
| A writable cgroup tree in Docker | not tried |
| NVIDIA MPS | not tried |
| The user's systemd manager starting again by itself after a kill, and outliving the next time memory runs out | not tried; it would end everything under it |
| Sub-agents seeing ASM's note | not tested |

**Tests to write with the code.**

| Area | Case |
| --- | --- |
| Admission | a job whose file cache turns into its own data doesn't take RAM promised to another job |
| Grants | a CLI suspended past its grant doesn't start its command |
| Nesting | a job run inside a job runs under the outer reservation or is refused, and never queues |
| Stops | a change of daemon after the stop is journaled and before the stop file exists |
| | a job that ends by itself with an `--on-stop` helper waiting |
| | an `--on-stop` command that hangs past the deadline |
| | a resumable job killed during its first save |
| | the checkpoint loop stopped in the middle of a step |
| Reviews | a command that exits and leaves a process: reviewed at once, reservation kept until the answer, and the job ends with the command's own result |
| | `job keep --ram` below what the job holds is refused |
| | a session that never answers is prompted once, also across two daemon restarts |
| | paused and queued time doesn't use up the TTL |
| | a low-priority job gives way, and the job it made way for starts before it does |
| | a low-priority job with nobody waiting isn't stopped |
| | a low-priority job that didn't confirm its save isn't made to give way again |
| Services | a client that exits right after it submits |
| | a client that crashes, with its prompt accepted afterwards |
| | a restart of instance A while A renders and B is idle |
| The manager | killed while jobs run: they end as `failed`, never as `done`, also when the daemon was restarted in between |
| | a grant whose scope can't be made goes back to its place |
| | a job lost twice isn't queued again by the daemon |
| | a session that lost three jobs gets one notice |
| The note | an agent launched before services exist, with the daemon then upgraded in place |
| | two daemon restarts with the same agent kept alive: one prompt, not three |

## Stages

**1. JOBS-1: the queue.**

- **Admission:** on measured RAM and GPU memory with owed growth, counted up
  to the hard ceiling; on CPUs; on shared or exclusive GPU compute; all or
  nothing. Refusing a request that can never fit, and the fit query.
- **Order:** priority and dominant share, backfill, the head wait limit.
- **Jobs:** each in its own scope with a hard ceiling and a CPU weight, the
  grant redeemed from inside the scope, a job inside a job, `ASM_JOB_ID`.
- **GPUs:** state kept as a list by UUID with one entry,
  `CUDA_VISIBLE_DEVICES` set for every job that declares GPU memory, and
  each job's GPUs recorded.
- **The TTL review:** its three causes, the notice, `job keep` and
  `job cancel` as answers. An unanswered review is marked in `job list`
  until the Jobs view exists.
- **CLI:** `job run`, `list` (with `--mine`), `show`, `keep`, `cancel`,
  `who`, `help`.
- **Sessions:** agent access for every session, the paragraph in each
  agent's note put together from the daemon's capabilities, the one prompt
  to agents already running.
- **Durability:** the journal, the owner file, forwarding from other
  daemons, restart recovery.
- **The user's systemd manager:** noticing that it died, reporting its jobs
  as lost, holding the queue until it is back, the check that it is
  protected, and the set-up step in the docs.
- **The user's controls from a shell:** move, hold, release, start,
  priority, cancel.
- **Sizes:** every job ends with declared against measured, and the peaks
  are stored.
- **For several hosts:** job ids as UUIDs with the node id, and the host's
  capacity in `GET /api/jobs`.
- **Not yet:** an overrun is reported and not handled. The sessions' lock
  stays in use ([The sessions' lock](#the-sessions-lock)).

**2. JOBS-UI: the Jobs view.**

- The button, the gauges, the running, waiting and ended lists, and the
  `jobs` event.
- Ordering by hand, start now, hold and release, priority, cancel, stop.
- Unanswered reviews under "Needs you", with Keep and Stop.
- The owning session is told of each action.

**3. JOBS-2: overruns and services.** Built, without swapping out
([As built](#as-built)). The lock is a fallback now, for when Comfy Studio
doesn't take turns.

- **Overruns:** the soft limit as a tripwire, with extend, pause, resume and
  the stuck queue. GPU memory sampling.
- **Stopping a job so that it can save:** one way of asking per job (file,
  signal or `--on-stop`), the saved file, the time and room to save,
  `--resumable`, `--resume-with` and `job rerun`.
- **At the TTL:** `job cancel --requeue` as an answer, and low-priority jobs
  giving way. Both need a job that can save.
- **Sizes:** requests corrected from history.
- **Services:** configuration, one job at a time, measurement on the
  service, reclaim, cancel of a job's own prompts only, `job service`,
  `job prompt-id` and following each prompt to its outcome, restarts and
  maintenance jobs on a named instance, and noticing a service restarted
  under a job. The sessions' lock is retired.
- **In the Jobs view:** pause, resume, give room, swap out, the stuck panel
  with `on_stuck`, and the services list with its actions.

**4. JOBS-3: unqueued work.** Built ([As built](#as-built)), but for the last.

- Session badges.
- The nudge for unqueued work.
- Sessions in their own cgroups, with limits per session and over all sessions.
  Only where the user's systemd manager is protected.
- An early-OOM daemon as an optional root-level backstop, in the setup docs.

**Not in any stage.**

- **Several GPUs.** Nothing beyond the list of one is built until a second
  GPU exists. A second GPU then adds the choice between GPUs, `--gpus`,
  `--gpu-device` and service instances, without changing what is there.
- **Choosing a host.** It belongs to the pool work
  ([Several hosts](#several-hosts)).

## As built

What was built differently from the text above, or left out, stage by stage. The
code is `crates/daemon/src/jobs/` and `client/src/components/JobsDialog.tsx`.

**The queue** (JOBS-1):

- **Settings are environment variables**, `ASM_JOBS_*`
  ([`setup.md`](setup.md#the-job-queue)). The proposed defaults of the open
  decisions are the ones in use.
- **Which daemon may own the queue.** Only one on the default data directory.
  A daemon with its own (`ASM_DATA_DIR`: a dev stack, a test) never takes the
  host's queue, not even while nobody keeps it: it only passes its sessions'
  jobs on. `ASM_JOBS_DIR` gives a daemon a private queue, which tests use.
- **Forwarding** carries the caller in headers beside the owner's secret, on
  the ordinary `/api/jobs` routes. Instead of a stream, a daemon asks the owner
  every 5 s for what to type into its sessions.
- **One version of the note per session**, not two: the newest its agent was
  given, at launch or typed. Running agents are told one at a time, 30 s
  apart, and copilots aren't told.
- **`job start`** has both meanings: with `-- <command>` it is the internal
  step, without it the user starts a job out of turn.
- **The user's actions** are printed by the job's CLI and not kept in an
  events table.
- **A review can go unheard.** Its notice is marked as typed just before it is
  typed, so a daemon that dies in between loses it rather than repeating it.
  The review then passes to the user after `review_wait`.
- **CPUs are reported as an average**, over the run and only for a job of 5 s
  or more: "declared 1 CPU, used 17.4 on average. Use `--cpus 18` next time."
  The figure never exceeds what this host hands out, since a job asking for
  more is refused. A trial render had declared the default of 1 and kept 17
  busy, and nothing said so. Less is advised only below a third of what was
  declared: the same render used 9 beside another one on the GPU, which says
  how crowded it was and not what it needs.
- **Only a finished job is told that less is enough.** One that failed or was
  cancelled may have ended before it grew, and an agent that lowers its figure
  then has its next run killed.
- **A job under 5 s is told no peak** unless it was over what it declared or
  was killed. Jobs are measured once a second, and one that took 100 MB for a
  moment was reported at 7 MB. A job killed at its ceiling counts as having
  reached it, whatever the last measurement said.
- **A job told to stop by a signal is `cancelled`,** as one is that was still
  waiting. Agents stop their work by stopping the tool call it runs in, or
  with `kill`, and on the first day 16 of the 57 jobs listed as `failed` had
  ended that way. It counts when `SIGTERM`, `SIGINT` or `SIGHUP` ended the
  command, or reached its `job run` and the command then exited with an
  error. The reason names the signal. `SIGKILL` isn't among them: the kernel
  sends it too. A command that exits with 0 is `done` all the same.
- **The daemon's log** has a line when a job is queued, starts, goes back in
  line, is up for review and ends. Never its command, which may hold a
  password.
- **An update doesn't cost a waiting job.** `job run` enters its scope through
  `/proc/<pid>/exe`, not its path. The first restart with jobs in line failed
  one that way: the build had replaced the file while it waited.
- **Not verified:** the manager dying under real jobs. Its handling is tested
  against a fake host only, because killing the real one ends every service
  of the user's.

Tests: the Rust tests beside the code, and `scripts/job-queue-test.mjs`, which
runs real scopes, stand-in agents and a second daemon.

**The Jobs view** (JOBS-UI):

- **One button for all hosts,** at the top since 2026-12-30. It was on each
  host's row in the session list before, where it had to be looked for. It is
  absent while no connected host has a queue.
- **The `jobs` event carries counts**: `{"t":"jobs","running":n,"waiting":n,
  "needs":n}`, on connect and at most once a second after a change. The button
  shows them without fetching anything. A daemon that passes jobs on to another
  sends `"elsewhere":true` instead, because the owner's changes don't reach it,
  and it adds nothing to the button's number.
- **`needs`** in `GET /api/jobs` lists what waits for the user: `manager`,
  `review` with the job's number, and `outside`, a job that has been short for
  a minute of memory that no job holds. The daemon decides, so the button, the
  view and a later client agree.
- **`GET /api/jobs/:id/start`** answers what Start now would take of the
  reserve, or why it can't, for the text of the confirmation. The queue is asked
  again when the user confirms.
- **Hold all** is a flag in the journal and outlives the daemon. It holds jobs
  that come later as well. `start` still starts one: that is the user's choice
  too. `job hold all`, `job release all` and `job move auto` are the shell's
  form of the three queue-wide actions.
- **Ended lately shows the last 10 jobs.** The journal keeps the rest, and
  `job show N` and `job history` read them.

Test: `scripts/jobs-view-test.mjs`, a real page on a real queue, desktop and
phone width.

**Overruns** (JOBS-2):

- **A job is over its reservation when it holds more than it declared**, as
  measured once a second. The count of `memory.high` events isn't used: it also
  rises when only the page cache is large.
- **No swapping out.** The host has no swap, so it couldn't be tried, and the
  Jobs view doesn't offer it. Open decision 5 stands.
- **GPU memory over the reservation pauses a job only when it came out of the
  reserve** or of what another job was promised. It is taken already, and a
  pause doesn't give it back.
- **One that started earlier is served first.** Room an earlier job still grows
  into isn't given to a later one, or both would stand still.
- **A job that is alone and needs more than the host has** is stopped at once and
  says so: waiting would never end.
- **Choices for a stuck queue carry its number**, giving a job the reserve as
  well as stopping one.

**Stopping so that a job can save** (JOBS-2):

- **Room to save is lent only to jobs that said they can save**, down to
  `floor` and never further.
- **Queued again means the same `job run` goes on waiting**, so it must still be
  alive. If it isn't, the job is over, and `job rerun N` starts it from its
  record.
- **A report of how a command ended names its start.** The queue can see a job's
  cgroup empty, and start the job again, before `job run` has reported the
  first end.
- **A session gets one letter for a stop by the queue**, when its outcome is
  known. That it began is printed by `job run` only.

**Sizes** (JOBS-2):

- **The last telling run counts**, not the highest: one that got done and ran
  5 s or more, or one that was stopped while it still grew. Kinds of jobs are
  told apart by name, or by command without one, and by directory.
- **`--ram` may be left out** once such a run is known.

**Services** (JOBS-2):

- **`kind = "comfyui"` replaces the sketched probes.** What the queue does with a
  service (its list of prompts, the outcome of one, cancel, free) doesn't fit
  into a few configured requests. Another service needs another kind in
  `jobs/services.rs`. There is one job at a time, with no `slots`.
- **Services are asked on a thread of their own**, once a second and only while
  some job could care. A service that hangs doesn't hold up the queue.
- **Nothing starts on an answer older than 10 s**, and a service that doesn't
  answer takes no job. The user can still start a maintenance job on it.
- **Work that came from outside** keeps the service taken like a job does. Only the
  user's Start now goes past it, and nothing goes past another job.
- **What a job in a service still needs** is what it declared less what the
  service holds. Its growth counts while its own prompt runs, and only above
  what the service held at the start.
- **GPU memory a service takes is never an overrun**, and no later run is asked
  to reserve it. ComfyUI fills what is free and makes do with less: a render
  at 768 × 768 that asked for 7 GB peaked at 6.9 GB
  ([checked](#checked-on-the-development-host)).
- **A job is over when its command and all its prompts are.** `job run` waits for
  that, and exits with 1 when the command succeeded and a prompt didn't.
  A client that gives its prompts no id is followed by its client id, as far as
  the service's queue shows them.
- **A prompt that never turned up** holds the job, and after 15 s its session and
  the user are told. If the job is cancelled, the queue goes on looking, and
  takes the prompt out if it appears after all.
- **`job service restart` is a maintenance job** whose command is the restart. The
  daemon does it, by the unit in `jobs.toml`, and the job ends when the service
  answers again. The user can restart from the Jobs view at once.
- **The gap before a maintenance job starts** is as short as it can be made: the
  service's queue is read again when the job asks to be let through. A prompt
  sent straight to the service after that is lost with the restart.
- **The note names services only where one is set up.** Running agents are then
  told that part, once.
- **Not enforced, and not done here:** the sessions' `gpu-turn` lock lives in
  other repositories, and is retired there.

Tests: `scripts/job-overrun-test.mjs` (jobs that grow, stop, save and go on),
`scripts/job-service-test.mjs` (a stand-in for ComfyUI in a unit of its own) and
`scripts/jobs-trouble-view-test.mjs` (the Jobs view for both).

**The badge** (JOBS-3):

- **`running 13 GB`, `queued 13 GB` or `paused`**, beside the agent's name on the
  session's row. The size is what its jobs reserved together, or what those that
  wait ask for. With several jobs the badge names what holds the session up
  first, and the rest shows on hover. A click opens the Jobs view.
- **It comes with the `jobs` event**, as `sessions`
  ([`session-events.md`](session-events.md)), so the page asks for nothing more.
- **None for the sessions of a daemon that passes jobs on**, for the reason it
  adds nothing to the button's number.

**The limits** (JOBS-3, `jobs/sessions.rs`, and `session_manager/limits.rs` for
the processes and the notice):

- **Moved, not started there.** The daemon moves each session's processes into
  `asm-session-<id>.scope` at its next look, every 5 s, and what they start is
  born there. The holder needn't know of it, so sessions that run when a daemon
  with limits first starts get theirs without a restart. Of those, only what they
  take from then on is counted.
- **Per session: 12 GB,** or half the RAM if that is less. The note tells agents
  to queue anything over 4 GB, and they are reminded at 5 GB.
- **All together: a third of the RAM, always.** Beyond that, what is free and
  neither owed to a running job nor kept back as `ASM_JOBS_FLOOR`. So with no job
  running they can use the whole machine. When a job takes the room, the limit
  comes down to 1 GB above what they hold, and doesn't rise with them again.
- **No soft limit.** Without swap there is nothing to reclaim from a process, so
  `memory.high` would only make an agent crawl.
- **The agent goes last.** The kernel kills the largest process, which can be the
  agent when a limit was reached by many small ones. In a session past half its
  limit, processes started more than 30 s after the agent are marked to be
  killed first (`oom_score_adj` 500). A burst that takes less than one look can
  still get ahead of the mark. `job start` removes it from a job.
- **The agent is told** once it is idle, with the limit that was reached, and
  once between two lines the user submits. A shell has nobody to tell. When the
  agent itself was killed, the session ends as `failed`, and the daemon's log says
  why.
- **Only the daemon that keeps the queue** does this. Sessions of a test daemon
  or a dev stack count to the session that started it. A private queue
  (`ASM_JOBS_DIR`) has a slice of its own inside the host's.
- **The holder stays** where it was started. It has no limit there, and outlives
  the manager, which would do its sessions no good. `scripts/start.sh` and the
  others start the install's own programs outside the cgroup of the session that
  runs them.
- **Containers have a limit of their own,** see below: Docker runs them outside
  every session.
- **Not covered:** GPU memory, and what a session puts into a systemd unit of its
  own. Of those, the reminder still counts a scope. A session that ends leaves
  what detached from it running, in its scope.
- **CPU:** every session has the same weight. Sessions together and jobs together
  have the same as well.
- **Rolling back:** an older daemon leaves the scopes and their limits, and no
  longer moves the one over all sessions. Take that off with
  `systemctl --user set-property --runtime asm-sessions.slice MemoryMax=infinity`.

Test: `scripts/session-limits-test.mjs`.

**The limit for containers** (JOBS-3, `jobs/queue/loose.rs`), since 2026-12-30:

- **What it is for.** A container that a session starts outside the queue is in
  a cgroup of Docker's, so the session's limit doesn't hold it. Early on
  2026-12-28 the machine ran out of memory and ComfyUI was killed, most likely
  because of such containers.
- **Those of one session may hold together what the session may,** 12 GB, in
  equal parts. Only the ones that are younger than a minute or hold 1 GB take a
  part, so a few small ones don't cost the large one its room.
- **Set through Docker** (`POST /containers/<id>/update`), since the cgroup
  belongs to root. New ones are looked for every second, which reads the cgroup
  tree and asks Docker only when there is a new one. In that second one can take
  what it likes.
- **Never above the limit it was started with,** and when a limit comes down, not
  closer than 512 MB to what the container holds. So the parts can add up to more
  than 12 GB for a while.
- **Whose it is** is told as for [`job who`](#containers): by the `docker run` in
  the session's cgroup, or else by the folders mounted in it. One that is known
  only by its folders is left alone while that session has a job, because a job
  may have started it with `docker run -d` and without the label.
- **Left alone:** a job's, one that no session is known to have started, and one
  that is older than 12 hours when the daemon first sees it.
- **The agent is told** when a process in one was killed at the limit, as for its
  own processes. Where the container went with it, Docker's `oom` events say so.
- **Docker can't take a limit off again,** only raise it. A container that turns
  out to serve something has the whole 12 GB after 12 hours. After a restart of
  the daemon the limit set here is taken for the container's own, so it isn't
  raised above that any more. The same goes for one that lives on after a
  rollback.
- **Not covered:** what `docker build` uses, Podman, and a Docker that the
  daemon's user may not ask.

Test: `scripts/session-containers-test.mjs`, with real containers.

**The nudge** (JOBS-3, `session_manager/unqueued.rs`):

- **What counts** is memory the kernel can't drop, of every process below the
  session's or with its environment, and of the containers it started. Not a
  job's, and not a systemd service's: the queue counts those itself. GPU memory
  isn't looked at.
- **It asks for a script that queues itself,** not only for the queue next time,
  and so does the notice after a kill ([why](#the-note)).
- **Every 10 s, and at the second look in a row over the limit.** With 750
  processes on the host that is 0.6 % of one core, measured with a debug build.
  Shared memory is counted once, which takes most of a second for a process of
  30 GB, so that is done only when the session would be told.
- **When the agent is idle**, like every job prompt. Work that ended meanwhile is
  still reported, as over.
- **It can't go on by itself.** Until the user submits a line, an agent is told
  again only of twice as much as the last time: from 5 GB on a host of 92 GB, five
  times at most. After that line, work it was told of isn't brought up again while
  it goes on, and new work is. The daemon forgets all of this when it restarts.
- **Agents only.** A shell has nobody to tell, and a copilot only reads and
  reviews.

Tests: `scripts/unqueued-work-test.mjs`, containers in
`scripts/session-containers-test.mjs`, and the badge in
`scripts/jobs-view-test.mjs`.

**Containers** (`jobs/docker.rs` says whose they are, `jobs/queue/containers.rs`
does the rest): as in [Containers](#containers). A job's record keeps its
containers, so a daemon that takes over knows them. Pausing and stopping go
through Docker's socket, and a job that is paused has its containers paused at
the next look, a second later. Test: `scripts/job-docker-test.mjs`, with real
containers.

**The share of the queue** (`jobs/queue/share.rs`): as in
[The share of the queue](#the-share-of-the-queue).

- **It costs** about 0.2 % of one core with 15 sessions. A look every 10 s that
  also read the agents' memory took 0.7 %.
- **While it counts, each service is looked at every 30 s** also when no job
  needs one. Otherwise work past the queue would be missed, or be taken for
  going on long after it was over.
- **The first half minute** of such work isn't counted.

Tests: `scripts/job-share-test.mjs`, which runs the same work in a job and beside
it and expects half each, and in a shell too, which must change nothing.

## Open decisions

1. **Reserve.** 8 GB of RAM and 1 GB of GPU memory are proposed defaults.
2. **Overrun with no room.** Proposed: pause. The alternative is to kill the
   job at once, which is simpler and loses its work.
3. **Backfill and the head wait limit.** Proposed: backfill on, 10 minutes.
4. **When every job is paused.** Proposed: `on_stuck = "ask-then-stop"`. The
   Jobs view asks, and after 10 minutes with no answer the daemon stops the
   job that started last and tells its session. The daemon runs a stopped
   job again by itself only when it was submitted with `--rerun` or
   `--resumable`. The alternatives are to always wait for the user, or never
   to.
5. **Swap.** Proposed: add a swap file of about 64 GB on the host, so a paused
   job can be swapped out instead of stopped. It is a host change made as
   root, outside ASM.
6. **CPU and GPU compute.** Proposed: CPUs are admitted up to the host's
   cores less 4 and shared between jobs by weight, with no cap and no
   guaranteed minimum. GPU compute is shared by at most 2 jobs unless a job
   asks for it alone. NVIDIA's MPS could divide GPU time and limit GPU
   memory per process. Every GPU process on the host, the services included,
   would have to run through it. Not planned.
7. **Unqueued heavy work.** Proposed: nudge only. A limit per session arrives
   with JOBS-3 and can be left off.
8. **Stopping a running job for a waiting one.** The stop file and the
   steps around it exist for stuck jobs and for stops by the user. They
   also let a waiting job make a running one save and give way, as
   `GPU_TURN_GIVE_WAY` lets a session ask. Decided by the user on
   2026-12-25: a low-priority job gives way when its TTL runs out. Proposed:
   only when it is `--resumable` and someone is waiting, and at no other
   time automatically. Otherwise the user does it from the Jobs view.
9. **Choosing between GPUs**, once there are several. Proposed: an idle GPU
   first, then the tightest fit. The alternative packs jobs onto one GPU to
   keep another wholly free, at the cost of jobs sharing a GPU's time.
10. **Who may restart a shared service.** Proposed: agents may, through a
    maintenance job (`maintenance = "agents"`). No session's job can be
    lost that way. A prompt sent to ComfyUI directly, in the instant before
    the restart, can be. The alternative is `maintenance = "user"`: every
    restart waits for the user's confirmation.
11. **What the Jobs view may overrule.** Proposed: the order and the reserve,
    never measured free memory and never memory a running job is owed.
    Agents can't reorder, and can lower a job's priority but not raise it.
12. **A request below what the job is known to need.** Proposed: the daemon
    raises it and says so, unless the job passes `--as-declared`. The
    alternative only warns, and leaves the agent to repeat the overrun.
13. **Time to save.** Proposed: 2 minutes, up to 10 on request, with the
    reserve lent to the job for that time.
14. **How agents already running learn of the queue.** Proposed: ASM types
    the note into each one once, when it is next idle, and the note is in
    its instructions from its next relaunch. That starts one turn in about
    fifteen sessions. The alternative tells nobody, and running agents learn
    at their next relaunch or from the reminder for unqueued work.
15. **The TTL.** Decided by the user on 2026-12-25: when it runs out, the
    owning session reviews whether the job is over. Proposed: 2 hours by
    default and 12 at most, an early review after 20 minutes without
    activity, and after 30 minutes with no answer the user is asked and
    nothing is stopped. The alternative, `on_no_answer = "stop"`, frees the
    resources on a host nobody watches and can end a job that was working.
16. **The user's systemd manager.** Proposed: protect it with the root
    set-up step before JOBS-1 is used, and require that for JOBS-3. While it
    is down, hold the queue. The alternative is to go on in degraded mode,
    which keeps jobs moving on a host nobody watches and gives up the hard
    ceiling.
