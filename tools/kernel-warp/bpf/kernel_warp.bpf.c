// SPDX-License-Identifier: MIT OR GPL-2.0
/*
 * kernel-warp: a hybrid-CPU aware sched_ext scheduler.
 *
 * Three global dispatch queues (DSQs):
 *
 *   DSQ_AUDIO_RT     FIFO   audio servers and clients; preempts lower classes
 *   DSQ_INTERACTIVE  vtime  desktop, shells, games, anything unclassified
 *   DSQ_BACKGROUND   vtime  compilers, browsers, batch jobs
 *
 * AUDIO_RT and INTERACTIVE are placed on P-cores, BACKGROUND on E-cores with
 * overflow onto idle P-cores. Every CPU can still consume every DSQ, so the
 * scheduler stays work conserving, and a per-CPU starvation guard bounds how
 * long any DSQ can be passed over.
 */
#include "vmlinux.h"
#include <bpf/bpf_helpers.h>
#include <bpf/bpf_tracing.h>
#include <bpf/bpf_core_read.h>

char LICENSE[] SEC("license") = "Dual MIT/GPL";

/* Keep these in sync with src/bpf_loader.rs. */
#define MAX_CPUS	512
#define NR_CLASSES	3
#define NR_BUCKETS	24
#define COMM_LEN	16
#define EXIT_MSG_LEN	256

#define DSQ_AUDIO_RT	0
#define DSQ_INTERACTIVE	1
#define DSQ_BACKGROUND	2

/* A class is also the ID of the DSQ that serves it. */
#define CLASS_AUDIO_RT		DSQ_AUDIO_RT
#define CLASS_INTERACTIVE	DSQ_INTERACTIVE
#define CLASS_BACKGROUND	DSQ_BACKGROUND
#define CLASS_IDLE		NR_CLASSES

#define private(name)	SEC(".data." #name) __hidden __attribute__((aligned(8)))

#define PF_KTHREAD_FLAG	0x00200000
#define NICE_0_PRIO	120

/* Set by userspace before load. */
struct kw_config {
	u64 slice_ns[NR_CLASSES];
	u64 starve_ns;
	u32 nr_cpus;		/* highest possible CPU id + 1 */
	u32 nr_ecores;		/* 0 on homogeneous machines */
	u32 strict_overflow;	/* protect SMT siblings of latency tasks */
	u32 preempt_interactive;
	u32 nr_online;		/* number of online CPUs */
	u32 pad;
	u8 cpu_is_ecore[MAX_CPUS];
	s16 smt_sibling[MAX_CPUS]; /* -1 when the core has one thread */
};

const volatile struct kw_config cfg;

struct cpu_stats {
	u64 direct;		/* dispatched straight to an idle CPU */
	u64 enqueued[NR_CLASSES];
	u64 dispatched[NR_CLASSES];
	u64 preempt_kicks;
	u64 overflow_p;		/* background placed on an idle P-core */
	u64 spill_e;		/* latency classes consumed by an E-core */
	u64 starve_rescues;
	u64 lat_count[NR_CLASSES];
	u64 lat_sum_ns[NR_CLASSES];
	u64 lat_max_ns[NR_CLASSES];
};

struct cpu_ctx {
	u64 last_served[NR_CLASSES];
};

struct task_ctx {
	u64 wake_ns;
	u64 run_start_ns;
	u32 class;
};

struct kw_exit_info {
	u32 kind;
	u32 pad;
	s64 exit_code;
	char reason[EXIT_MSG_LEN];
	char msg[EXIT_MSG_LEN];
};

struct {
	__uint(type, BPF_MAP_TYPE_HASH);
	__uint(max_entries, 1024);
	__type(key, char[COMM_LEN]);
	__type(value, u32);
} class_map SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_TASK_STORAGE);
	__uint(map_flags, BPF_F_NO_PREALLOC);
	__type(key, int);
	__type(value, struct task_ctx);
} task_ctxs SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_PERCPU_ARRAY);
	__uint(max_entries, 1);
	__type(key, u32);
	__type(value, struct cpu_ctx);
} cpu_ctxs SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_PERCPU_ARRAY);
	__uint(max_entries, 1);
	__type(key, u32);
	__type(value, struct cpu_stats);
} stats_map SEC(".maps");

/* Wake-to-run latency, log2 microsecond buckets, NR_BUCKETS per class. */
struct {
	__uint(type, BPF_MAP_TYPE_PERCPU_ARRAY);
	__uint(max_entries, NR_CLASSES * NR_BUCKETS);
	__type(key, u32);
	__type(value, u64);
} lat_hist SEC(".maps");

struct {
	__uint(type, BPF_MAP_TYPE_ARRAY);
	__uint(max_entries, 1);
	__type(key, u32);
	__type(value, struct kw_exit_info);
} exit_map SEC(".maps");

private(KW) struct bpf_cpumask __kptr *pcore_mask;
private(KW) struct bpf_cpumask __kptr *ecore_mask;

/* Class currently running on each CPU, used to pick preemption victims. */
u8 running_class[MAX_CPUS] = { [0 ... MAX_CPUS - 1] = CLASS_IDLE };
u64 vtime_now[NR_CLASSES];

static __always_inline struct cpu_stats *this_stats(void)
{
	u32 zero = 0;

	return bpf_map_lookup_elem(&stats_map, &zero);
}

#define STAT_INC(field)					\
	do {						\
		struct cpu_stats *__s = this_stats();	\
		if (__s)				\
			__s->field++;			\
	} while (0)

/*
 * Mask an already range-checked CPU id. The barrier stops clang from dropping
 * the mask or indexing with a register copy the verifier has not bounded.
 */
static __always_inline u32 cpu_idx(u32 cpu)
{
	barrier_var(cpu);
	return cpu & (MAX_CPUS - 1);
}

_Static_assert((MAX_CPUS & (MAX_CPUS - 1)) == 0, "MAX_CPUS must be a power of 2");

static __always_inline bool cpu_is_ecore(s32 cpu)
{
	return cpu >= 0 && cpu < MAX_CPUS && cfg.cpu_is_ecore[cpu_idx(cpu)];
}

static __always_inline u64 class_slice(u32 class)
{
	return class < NR_CLASSES ? cfg.slice_ns[class] : SCX_SLICE_DFL;
}

/* Constant offsets only, so the verifier can bound every stack access. */
static __always_inline bool has_exe_suffix(const char comm[COMM_LEN])
{
	int i;

#pragma unroll
	for (i = 0; i <= COMM_LEN - 5; i++) {
		if (comm[i] == '.' && comm[i + 1] == 'e' && comm[i + 2] == 'x' &&
		    comm[i + 3] == 'e' && comm[i + 4] == '\0')
			return true;
	}
	return false;
}

/*
 * Classification: thread comm, then thread group leader comm (so that worker
 * threads inherit their program's class), then heuristics.
 */
static u32 classify(struct task_struct *p)
{
	char comm[COMM_LEN] = {};
	char leader_comm[COMM_LEN] = {};
	struct task_struct *leader;
	u32 *class;

	bpf_probe_read_kernel_str(comm, sizeof(comm), p->comm);
	class = bpf_map_lookup_elem(&class_map, comm);
	if (class && *class < NR_CLASSES)
		return *class;

	leader = p->group_leader;
	if (leader && leader != p) {
		BPF_CORE_READ_STR_INTO(&leader_comm, leader, comm);
		class = bpf_map_lookup_elem(&class_map, leader_comm);
		if (class && *class < NR_CLASSES)
			return *class;
	}

	/* Wine/Proton games keep their Windows image name. */
	if (has_exe_suffix(comm))
		return CLASS_INTERACTIVE;

	if (!(p->flags & PF_KTHREAD_FLAG) && p->static_prio > NICE_0_PRIO)
		return CLASS_BACKGROUND;

	return CLASS_INTERACTIVE;
}

static __always_inline struct task_ctx *get_task_ctx(struct task_struct *p)
{
	return bpf_task_storage_get(&task_ctxs, p, 0,
				    BPF_LOCAL_STORAGE_GET_F_CREATE);
}

/* The preferred CPU domain of a class. */
static __always_inline const struct cpumask *domain_mask(bool ecore)
{
	struct bpf_cpumask *mask = ecore ? ecore_mask : pcore_mask;

	return (const struct cpumask *)mask;
}

/* Claim an idle CPU for @p in one domain, or return a negative value. */
static __always_inline s32 pick_idle_in(struct task_struct *p, s32 prev_cpu,
					u64 wake_flags, bool ecore, u64 flags)
{
	const struct cpumask *mask = domain_mask(ecore);

	if (!mask)
		return -1;

	return scx_bpf_select_cpu_and(p, prev_cpu, wake_flags, mask, flags);
}

/*
 * Idle CPU search honouring class placement: latency classes look at P-cores,
 * background looks at E-cores and then overflows to an idle P-core.
 */
static s32 pick_idle_for_class(struct task_struct *p, s32 prev_cpu,
			       u64 wake_flags, u32 class)
{
	bool background = class == CLASS_BACKGROUND && cfg.nr_ecores;
	s32 cpu;

	cpu = pick_idle_in(p, prev_cpu, wake_flags, background, 0);
	if (cpu >= 0 || !background)
		return cpu;

	cpu = pick_idle_in(p, prev_cpu, wake_flags, false,
			   cfg.strict_overflow ? SCX_PICK_IDLE_CORE : 0);
	if (cpu >= 0)
		STAT_INC(overflow_p);

	return cpu;
}

static __always_inline bool affinity_restricted(const struct task_struct *p)
{
	return p->nr_cpus_allowed < cfg.nr_online;
}

/*
 * The DSQ a task is queued on, normally the one matching its class.
 * Background tasks with restricted affinity use DSQ_INTERACTIVE instead: the
 * CPUs they may use can all be refusing background work (SMT protection), and
 * nothing else could then run them. So every task in DSQ_BACKGROUND can run
 * on any E-core.
 */
static __always_inline u32 queue_for(const struct task_struct *p, u32 class)
{
	if (class == CLASS_AUDIO_RT)
		return DSQ_AUDIO_RT;
	if (class == CLASS_BACKGROUND && !affinity_restricted(p))
		return DSQ_BACKGROUND;
	return DSQ_INTERACTIVE;
}

/* Preempt a P-core running something less important than @class. */
static bool preempt_lower_class(struct task_struct *p, u32 class)
{
	u32 nr = cfg.nr_cpus;
	u32 start = bpf_get_smp_processor_id();
	s32 victim = -1;
	u32 victim_class = class;
	u32 i;

	if (nr == 0 || nr > MAX_CPUS)
		return false;

	bpf_for(i, 0, nr) {
		u32 cpu = (start + i) % nr;
		u32 running;

		if (cpu >= MAX_CPUS || cpu_is_ecore(cpu))
			continue;

		running = running_class[cpu_idx(cpu)];
		if (running >= NR_CLASSES || running <= victim_class)
			continue;
		if (!bpf_cpumask_test_cpu(cpu, p->cpus_ptr))
			continue;

		/* Prefer the least important victim. */
		victim = cpu;
		victim_class = running;
		if (running == CLASS_BACKGROUND)
			break;
	}

	if (victim >= 0 && victim < MAX_CPUS) {
		/* Claim it so a burst of wakeups spreads over victims. */
		running_class[cpu_idx(victim)] = class;
		scx_bpf_kick_cpu(victim, SCX_KICK_PREEMPT);
		STAT_INC(preempt_kicks);
		return true;
	}
	return false;
}

SEC("struct_ops/kw_select_cpu")
s32 BPF_PROG(kw_select_cpu, struct task_struct *p, s32 prev_cpu, u64 wake_flags)
{
	u32 class = classify(p);
	s32 cpu;

	cpu = pick_idle_for_class(p, prev_cpu, wake_flags, class);
	if (cpu >= 0) {
		scx_bpf_dsq_insert(p, SCX_DSQ_LOCAL, class_slice(class), 0);
		STAT_INC(direct);
		return cpu;
	}

	return prev_cpu;
}

SEC("struct_ops/kw_enqueue")
void BPF_PROG(kw_enqueue, struct task_struct *p, u64 enq_flags)
{
	u32 class = classify(p);
	u64 slice = class_slice(class);
	u32 dsq;
	s32 cpu;

	/* Per-CPU tasks have nowhere else to go; don't queue them globally. */
	if (p->nr_cpus_allowed == 1) {
		if (class == CLASS_AUDIO_RT)
			enq_flags |= SCX_ENQ_PREEMPT;
		scx_bpf_dsq_insert(p, SCX_DSQ_LOCAL, slice, enq_flags);
		return;
	}

	dsq = queue_for(p, class);
	if (dsq == DSQ_AUDIO_RT) {
		scx_bpf_dsq_insert(p, DSQ_AUDIO_RT, slice, enq_flags);
		STAT_INC(enqueued[CLASS_AUDIO_RT]);
	} else if (dsq < NR_CLASSES) {
		u64 now = vtime_now[dsq];
		u64 vtime = p->scx.dsq_vtime;

		/*
		 * Bound the credit a sleeper keeps and the debt a task
		 * carries over from another class's clock.
		 */
		if (now >= slice && vtime < now - slice)
			vtime = now - slice;
		else if (vtime > now + slice * 4)
			vtime = now + slice * 4;

		scx_bpf_dsq_insert_vtime(p, dsq, slice, vtime, enq_flags);
		STAT_INC(enqueued[dsq]);
	}

	/* select_cpu already failed to find an idle CPU for wakeups. */
	if (!(enq_flags & SCX_ENQ_CPU_SELECTED)) {
		cpu = pick_idle_for_class(p, scx_bpf_task_cpu(p), 0, class);
		if (cpu >= 0) {
			scx_bpf_kick_cpu(cpu, SCX_KICK_IDLE);
			return;
		}
	}

	/* Latency classes first try to stay on P-cores by preempting. */
	if ((class == CLASS_AUDIO_RT ||
	     (class == CLASS_INTERACTIVE && cfg.preempt_interactive &&
	      (enq_flags & SCX_ENQ_WAKEUP))) &&
	    preempt_lower_class(p, class))
		return;

	/* No idle CPU in the preferred domain: let an idle E-core help. */
	if (class != CLASS_BACKGROUND && cfg.nr_ecores) {
		cpu = pick_idle_in(p, scx_bpf_task_cpu(p), 0, true, 0);
		if (cpu >= 0) {
			scx_bpf_kick_cpu(cpu, SCX_KICK_IDLE);
			return;
		}
	}

	/* A pinned task must not wait while a CPU it may use sleeps. */
	if (affinity_restricted(p)) {
		cpu = scx_bpf_pick_idle_cpu(p->cpus_ptr, 0);
		if (cpu >= 0)
			scx_bpf_kick_cpu(cpu, SCX_KICK_IDLE);
	}
}

/*
 * On strict profiles a P thread does not pull background work while its SMT
 * sibling runs a latency-sensitive task.
 */
static __always_inline bool background_blocked(s32 cpu)
{
	s32 sibling;
	u32 running;

	if (!cfg.strict_overflow || !cfg.nr_ecores || cpu_is_ecore(cpu))
		return false;
	if (cpu < 0 || cpu >= MAX_CPUS)
		return false;

	sibling = cfg.smt_sibling[cpu_idx(cpu)];
	if (sibling < 0 || sibling >= MAX_CPUS)
		return false;

	running = running_class[cpu_idx(sibling)];
	return running == CLASS_AUDIO_RT || running == CLASS_INTERACTIVE;
}

static __always_inline bool consume(struct cpu_ctx *cctx, s32 cpu, u32 dsq,
				    u64 now)
{
	if (dsq >= NR_CLASSES || !scx_bpf_dsq_move_to_local(dsq))
		return false;

	cctx->last_served[dsq] = now;
	STAT_INC(dispatched[dsq]);
	if (dsq != DSQ_BACKGROUND && cpu_is_ecore(cpu))
		STAT_INC(spill_e);
	return true;
}

SEC("struct_ops/kw_dispatch")
void BPF_PROG(kw_dispatch, s32 cpu, struct task_struct *prev)
{
	u64 now = bpf_ktime_get_ns();
	bool ecore = cpu_is_ecore(cpu);
	struct cpu_ctx *cctx;
	u32 zero = 0;
	u32 order[NR_CLASSES];
	int i;

	cctx = bpf_map_lookup_elem(&cpu_ctxs, &zero);
	if (!cctx)
		return;

	order[0] = DSQ_AUDIO_RT;
	order[1] = ecore ? DSQ_BACKGROUND : DSQ_INTERACTIVE;
	order[2] = ecore ? DSQ_INTERACTIVE : DSQ_BACKGROUND;

	/* Starvation guard: serve a DSQ that has been passed over too long. */
#pragma unroll
	for (i = 0; i < NR_CLASSES; i++) {
		u32 dsq = i;

		if (!scx_bpf_dsq_nr_queued(dsq)) {
			cctx->last_served[i] = now;
			continue;
		}
		if (now - cctx->last_served[i] > cfg.starve_ns &&
		    consume(cctx, cpu, dsq, now)) {
			STAT_INC(starve_rescues);
			return;
		}
	}

#pragma unroll
	for (i = 0; i < NR_CLASSES; i++) {
		if (order[i] == DSQ_BACKGROUND && background_blocked(cpu))
			continue;
		if (consume(cctx, cpu, order[i], now))
			return;
	}

	/* Nothing queued: let prev continue with its own class's slice. */
	if (prev && (prev->scx.flags & SCX_TASK_QUEUED))
		scx_bpf_task_set_slice(prev, class_slice(classify(prev)));
}

SEC("struct_ops/kw_runnable")
void BPF_PROG(kw_runnable, struct task_struct *p, u64 enq_flags)
{
	struct task_ctx *tctx;

	if (!(enq_flags & SCX_ENQ_WAKEUP))
		return;

	tctx = get_task_ctx(p);
	if (tctx)
		tctx->wake_ns = bpf_ktime_get_ns();
}

static __always_inline void record_latency(u32 class, u64 delta_ns)
{
	struct cpu_stats *stats = this_stats();
	u64 us = delta_ns / 1000;
	u32 bucket = 0, key;
	u64 *count;
	int i;

	if (class >= NR_CLASSES)
		return;

	/* bucket 0: <1us, bucket n: [2^(n-1), 2^n) us */
	for (i = 0; i < NR_BUCKETS - 1; i++) {
		if (!us)
			break;
		us >>= 1;
		bucket++;
	}

	key = class * NR_BUCKETS + bucket;
	count = bpf_map_lookup_elem(&lat_hist, &key);
	if (count)
		(*count)++;

	if (stats) {
		stats->lat_count[class]++;
		stats->lat_sum_ns[class] += delta_ns;
		if (delta_ns > stats->lat_max_ns[class])
			stats->lat_max_ns[class] = delta_ns;
	}
}

SEC("struct_ops/kw_running")
void BPF_PROG(kw_running, struct task_struct *p)
{
	s32 cpu = scx_bpf_task_cpu(p);
	u32 class = classify(p);
	u64 now = bpf_ktime_get_ns();
	struct task_ctx *tctx;
	u32 dsq;

	if (cpu >= 0 && cpu < MAX_CPUS)
		running_class[cpu_idx(cpu)] = class;

	dsq = queue_for(p, class);
	if (dsq != DSQ_AUDIO_RT && dsq < NR_CLASSES &&
	    p->scx.dsq_vtime > vtime_now[dsq])
		vtime_now[dsq] = p->scx.dsq_vtime;

	tctx = get_task_ctx(p);
	if (!tctx)
		return;

	tctx->class = class;
	tctx->run_start_ns = now;
	if (tctx->wake_ns) {
		if (now > tctx->wake_ns)
			record_latency(class, now - tctx->wake_ns);
		tctx->wake_ns = 0;
	}
}

SEC("struct_ops/kw_stopping")
void BPF_PROG(kw_stopping, struct task_struct *p, bool runnable)
{
	s32 cpu = scx_bpf_task_cpu(p);
	struct task_ctx *tctx;
	u64 used, weight;

	if (cpu >= 0 && cpu < MAX_CPUS)
		running_class[cpu_idx(cpu)] = CLASS_IDLE;

	tctx = bpf_task_storage_get(&task_ctxs, p, 0, 0);
	if (!tctx || !tctx->run_start_ns)
		return;

	/* Charge the time actually used, scaled by the task's weight. */
	used = bpf_ktime_get_ns() - tctx->run_start_ns;
	weight = p->scx.weight ? p->scx.weight : 100;
	scx_bpf_task_set_dsq_vtime(p, p->scx.dsq_vtime + used * 100 / weight);
	tctx->run_start_ns = 0;
}

SEC("struct_ops/kw_enable")
void BPF_PROG(kw_enable, struct task_struct *p)
{
	scx_bpf_task_set_dsq_vtime(p, vtime_now[DSQ_INTERACTIVE]);
}

static __always_inline int init_mask(struct bpf_cpumask **slot, bool ecore)
{
	struct bpf_cpumask *mask, *old;
	u32 i;

	mask = bpf_cpumask_create();
	if (!mask)
		return -12; /* -ENOMEM */

	bpf_for(i, 0, cfg.nr_cpus) {
		if (i >= MAX_CPUS)
			break;
		if (cpu_is_ecore(i) == ecore)
			bpf_cpumask_set_cpu(i, mask);
	}

	old = bpf_kptr_xchg(slot, mask);
	if (old)
		bpf_cpumask_release(old);
	return 0;
}

SEC("struct_ops.s/kw_init")
s32 BPF_PROG(kw_init)
{
	u32 dsq;
	int ret;

	if (cfg.nr_cpus == 0 || cfg.nr_cpus > MAX_CPUS)
		return -22; /* -EINVAL */

	for (dsq = DSQ_AUDIO_RT; dsq <= DSQ_BACKGROUND; dsq++) {
		ret = scx_bpf_create_dsq(dsq, -1);
		if (ret)
			return ret;
	}

	ret = init_mask(&pcore_mask, false);
	if (ret)
		return ret;
	return init_mask(&ecore_mask, true);
}

SEC("struct_ops/kw_exit")
void BPF_PROG(kw_exit, struct scx_exit_info *ei)
{
	struct kw_exit_info *info;
	u32 zero = 0;

	info = bpf_map_lookup_elem(&exit_map, &zero);
	if (!info)
		return;

	bpf_probe_read_kernel_str(info->reason, sizeof(info->reason), ei->reason);
	bpf_probe_read_kernel_str(info->msg, sizeof(info->msg), ei->msg);
	info->exit_code = ei->exit_code;
	info->kind = ei->kind;
}

/*
 * .struct_ops.link: registration is tied to a bpf_link, so the kernel falls
 * back to the default scheduler if the loader process dies for any reason.
 */
SEC(".struct_ops.link")
struct sched_ext_ops kernel_warp_ops = {
	.select_cpu	= (void *)kw_select_cpu,
	.enqueue	= (void *)kw_enqueue,
	.dispatch	= (void *)kw_dispatch,
	.runnable	= (void *)kw_runnable,
	.running	= (void *)kw_running,
	.stopping	= (void *)kw_stopping,
	.enable		= (void *)kw_enable,
	.init		= (void *)kw_init,
	.exit		= (void *)kw_exit,
	.timeout_ms	= 5000,
	.name		= "kernel_warp",
};
