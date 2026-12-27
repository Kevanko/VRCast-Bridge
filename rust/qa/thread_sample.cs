// Hosted Windows QA only. Sample the one synthetic encoder selected by
// windows_perf.py. No global trace, timer resolution or priority changes.
using System;
using System.Diagnostics;
using System.Globalization;
using System.Runtime.InteropServices;

static class ThreadSample
{
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode)]
    static extern IntPtr CreateWaitableTimerEx(IntPtr attributes, string name, uint flags, uint access);
    [DllImport("kernel32.dll")]
    static extern bool SetWaitableTimer(IntPtr timer, ref long due, int period, IntPtr callback, IntPtr state, bool resume);
    [DllImport("kernel32.dll")]
    static extern uint WaitForSingleObject(IntPtr handle, uint timeout);
    [DllImport("kernel32.dll")]
    static extern bool CloseHandle(IntPtr handle);
    [DllImport("kernel32.dll")]
    static extern bool QueryProcessCycleTime(IntPtr process, out ulong cycles);

    static int Main(string[] args)
    {
        if (Environment.GetEnvironmentVariable("RUNNER_ENVIRONMENT") != "github-hosted" ||
            Environment.GetEnvironmentVariable("VRCAST_OFFLINE") != "1" ||
            Environment.GetEnvironmentVariable("VRCAST_THREAD_SAMPLE") != "1" || args.Length != 1)
            return 2;
        using (var encoder = Process.GetProcessById(Int32.Parse(args[0], CultureInfo.InvariantCulture)))
        using (var observer = Process.GetCurrentProcess())
        {
            if (!String.Equals(encoder.ProcessName, "ffmpeg", StringComparison.OrdinalIgnoreCase)) return 3;
            // An auto-reset, high-resolution timer, private to this process.
            var timer = CreateWaitableTimerEx(IntPtr.Zero, null, 2, 0x00100002);
            if (timer == IntPtr.Zero) return 4;
            try
            {
                var rng = new Random(73);
                int running = 0, ready = 0, unknown = 0, n = 0, peak = 0;
                var bins = new int[16];
                ulong begin, end;
                if (!QueryProcessCycleTime(encoder.Handle, out begin)) return 5;
                var own = observer.TotalProcessorTime;
                var charged = encoder.TotalProcessorTime;
                var watch = Stopwatch.StartNew();
                while (watch.ElapsedMilliseconds < 10000)
                {
                    // Irregular sampling independent of 30 Hz frames and
                    // the observed 15.625 ms Windows CPU accounting grid.
                    long due = -rng.Next(40000, 175001);
                    if (!SetWaitableTimer(timer, ref due, 0, IntPtr.Zero, IntPtr.Zero, false) ||
                        WaitForSingleObject(timer, 1000) != 0) return 6;
                    encoder.Refresh();
                    if (encoder.HasExited) return 7;
                    int active = 0;
                    foreach (ProcessThread thread in encoder.Threads)
                    {
                        using (thread)
                        {
                            switch (thread.ThreadState)
                            {
                                case ThreadState.Running: active++; break;
                                case ThreadState.Ready: ready++; break;
                                case ThreadState.Unknown: unknown++; break;
                            }
                        }
                    }
                    running += active;
                    peak = Math.Max(peak, active);
                    n++;
                    bins[(int)((watch.ElapsedTicks * 1024 / Stopwatch.Frequency) % 16)]++;
                }
                var span = watch.Elapsed.TotalSeconds;
                var accounted = (encoder.TotalProcessorTime - charged).TotalSeconds;
                var overhead = (observer.TotalProcessorTime - own).TotalSeconds;
                if (!QueryProcessCycleTime(encoder.Handle, out end)) return 8;
                Array.Sort(bins);
                // A rare unclassified thread is neither a known idle nor a
                // known running thread. Bound its contribution explicitly.
                double unknownPct = unknown * 100.0 / n;
                Console.WriteLine(String.Format(CultureInfo.InvariantCulture,
                    "n={0} running_pct={1:F2} ready_pct={2:F2} charged_pct={3:F2} mcycles_s={4:F2} observer_pct={5:F2} peak_running={6} unknown={7} min_phase_count={8} unknown_bound_pp={9:F3}",
                    n, running * 100.0 / n, ready * 100.0 / n, accounted * 100 / span,
                    (end - begin) / (span * 1.0e6), overhead * 100 / span, peak, unknown, bins[0], unknownPct));
                return n >= 350 && bins[0] > 0 && running > 0 && unknownPct <= 0.5 ? 0 : 9;
            }
            finally { CloseHandle(timer); }
        }
    }
}
