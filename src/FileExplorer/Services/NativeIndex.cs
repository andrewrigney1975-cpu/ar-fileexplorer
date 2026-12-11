using System.Runtime.InteropServices;
using System.Text.Json;

namespace FileExplorer.Services;

/// P/Invoke surface of fe_index.dll - the Rust indexing engine (src/fe-index) that owns every
/// write to search-index.db: the filesystem walk, the incremental diff, the bulk rebuild, the live
/// watchers and the single writer thread. Strings go across as NUL-terminated UTF-16; structured
/// arguments as JSON. Nothing calls back into .NET - SearchIndexService polls GetStats.
internal static class NativeIndex
{
    private const string Dll = "fe_index";

    public const int ScanFull = 0;
    public const int ScanRoots = 1;
    public const int ScanFolder = 2;

    public const int PhaseIdle = 0;
    public const int PhaseWalking = 1;
    public const int PhaseFinalizing = 2;

    public enum ScanStatus
    {
        Unknown = -1,
        Running = 0,
        Completed = 1,
        Cancelled = 2,
        Failed = 3,
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct Stats
    {
        public int IsScanning;
        public int Phase;
        public long EntriesWalked;
        public int PendingWrites;
        public int WriterBusy;
        public long LastScanUtcTicks;
        public long ScansFinished;
        public long WatcherBatches;
    }

    [DllImport(Dll, CharSet = CharSet.Unicode)]
    private static extern int fe_open(string dbPath, string? logPath);

    [DllImport(Dll, CharSet = CharSet.Unicode)]
    private static extern int fe_set_exclusions(string json);

    [DllImport(Dll, CharSet = CharSet.Unicode)]
    private static extern int fe_set_roots(string json);

    [DllImport(Dll, CharSet = CharSet.Unicode)]
    private static extern long fe_scan(int kind, string json);

    [DllImport(Dll)]
    private static extern int fe_scan_status(long id);

    [DllImport(Dll)]
    private static extern void fe_cancel_scan();

    [DllImport(Dll, CharSet = CharSet.Unicode)]
    private static extern long fe_exec(string json);

    [DllImport(Dll)]
    private static extern int fe_get_stats(out Stats stats);

    [DllImport(Dll, CharSet = CharSet.Unicode)]
    private static extern int fe_current_path([Out] char[]? buffer, int capacity);

    [DllImport(Dll, CharSet = CharSet.Unicode)]
    private static extern int fe_last_error([Out] char[]? buffer, int capacity);

    [DllImport(Dll)]
    private static extern void fe_shutdown();

    private static readonly JsonSerializerOptions Json = new() { PropertyNamingPolicy = JsonNamingPolicy.CamelCase };

    public static bool Open(string dbPath, string logPath) => fe_open(dbPath, logPath) == 0;

    public static bool SetExclusions(IEnumerable<string> appPrefixes, IEnumerable<string> contains, IEnumerable<string> segments, IEnumerable<string> userExcluded) =>
        fe_set_exclusions(JsonSerializer.Serialize(new
        {
            appPrefixes = appPrefixes.ToArray(),
            contains = contains.ToArray(),
            segments = segments.ToArray(),
            userExcluded = userExcluded.ToArray(),
        })) == 0;

    public static bool SetRoots(IEnumerable<string> roots) => fe_set_roots(JsonSerializer.Serialize(roots.ToArray())) == 0;

    public static long ScanFullRebuild(IEnumerable<string> roots) => fe_scan(ScanFull, JsonSerializer.Serialize(new { roots = roots.ToArray() }));

    public static long ScanRootsIncremental(IEnumerable<string> roots) => fe_scan(ScanRoots, JsonSerializer.Serialize(new { roots = roots.ToArray() }));

    public static long ScanFolderIncremental(string folder, string rootTag) => fe_scan(ScanFolder, JsonSerializer.Serialize(new { folder, rootTag }, Json));

    public static ScanStatus GetScanStatus(long id) => (ScanStatus)fe_scan_status(id);

    public static void CancelScan() => fe_cancel_scan();

    /// Runs the statements in one transaction on the native writer thread and blocks until they're
    /// done - every write to search-index.db goes through that one thread. Returns rows changed,
    /// or -1 (see LastError). Never call from the UI thread.
    public static long Exec(params (string Sql, object?[] Params)[] statements) =>
        fe_exec(JsonSerializer.Serialize(statements.Select(s => new { sql = s.Sql, @params = s.Params }).ToArray()));

    public static Stats GetStats() => fe_get_stats(out var stats) == 0 ? stats : default;

    public static string CurrentPath() => ReadString(fe_current_path);

    public static string LastError() => ReadString(fe_last_error);

    public static void Shutdown() => fe_shutdown();

    private static string ReadString(Func<char[]?, int, int> read)
    {
        var buffer = new char[1024];
        var length = read(buffer, buffer.Length);
        if (length >= buffer.Length)
        {
            buffer = new char[length + 1];
            length = read(buffer, buffer.Length);
        }

        return new string(buffer, 0, Math.Clamp(length, 0, buffer.Length - 1));
    }
}
