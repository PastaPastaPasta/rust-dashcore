#!/usr/bin/env bash
# ftrace.sh SECONDS OUT: scheduler events of all CPUs named in M7_TRACE_CPUS, from an ftrace instance of its own
i=/sys/kernel/tracing/instances/st3bm7; mkdir $i || exit 1
echo mono > $i/trace_clock; echo 16384 > $i/buffer_size_kb
[ -n "$M7_TRACE_CPUS" ] && python3 -c "
import sys
print(format(sum(1<<c for a in sys.argv[1].split(',') for c in range(int(a.split('-')[0]),int(a.split('-')[-1])+1)),'x'))" $M7_TRACE_CPUS | python3 -c "
s=input();s=s.zfill((len(s)+7)//8*8);print(','.join(s[k:k+8] for k in range(0,len(s),8)))" > $i/tracing_cpumask
for e in sched_switch sched_waking; do echo 1 > $i/events/sched/$e/enable; done
sleep $1; echo 0 > $i/tracing_on; cat $i/trace > $2; for e in sched_switch sched_waking; do echo 0 > $i/events/sched/$e/enable; done; rmdir $i; chmod a+r $2
