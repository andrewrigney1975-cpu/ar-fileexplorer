using FileExplorer.Helpers;
using Microsoft.Data.Sqlite;

namespace FileExplorer.Services;

public sealed record SearchIndexEntry(string Path, string Name, string DirectoryPath, bool IsDirectory, long SizeBytes, DateTimeOffset Modified, double? Rating = null);

/// A file row from the index reduced to what duplicate detection needs: its path and size. The
/// index no longer stores content hashes (the always-on MD5 backfill was removed - very expensive,
/// very seldom used); duplicate detection uses the indexed sizes to find candidates without walking
/// the tree and hashes only those candidates from disk.
public sealed record IndexedFile(string Path, long SizeBytes);

/// Background, opt-in, persistent filename index powering "Search Everywhere" (command palette
/// entry + standalone dialog) - a substring search across every file/folder under whichever roots
/// the user has added via Control Centre > Search Index, backed by SQLite instead of a live
/// per-search filesystem walk (see FileSystemService.SearchRecursive for that older, still-existing
/// per-pane recursive search - this is a separate, opt-in, whole-index feature).
///
/// Deliberately NOT built on the USN journal (the Everything/voidtools approach) - reading it needs
/// a raw volume handle, which requires administrator rights, and this app is unpackaged and
/// pitched as "just run the exe," never asking for elevation. Also deliberately NOT built on the
/// OS's own Windows Search indexer - it only covers the user profile/Libraries by default.
///
/// Split of responsibilities:
/// - The native engine (fe_index.dll, Rust, src/fe-index - see NativeIndex) does every WRITE: the
///   parallel filesystem walk, full rebuilds (bulk load + one-pass index/FTS build + atomic swap),
///   incremental rescans (write only what changed), the per-root ReadDirectoryChangesW watchers,
///   and the single writer thread. Other writes (exclusions, root removal) are sent to that same
///   writer via NativeIndex.Exec, so there is still exactly one writer.
/// - This class keeps the roots list, exclusion lists, the rescan schedule, and every READ
///   (SearchAsync, Control Centre status, duplicate detection) on its own short-lived
///   Microsoft.Data.Sqlite connections, concurrent with the writer under WAL.
///
/// Freshness comes from the native watchers, backstopped by a periodic incremental rescan every
/// RescanIntervalHours (which, unlike the old wipe-and-rewrite rescan, writes nothing for an
/// unchanged tree).
public static class SearchIndexService
{
    private const int RescanIntervalHours = 24;
    private const int StatusPollMs = 300;

    // Raw SQL candidates fetched before any app-side fuzzy scoring/ranking happens - a hard cap on
    // how many rows come back from the FTS MATCH / LIKE query, ordered by name length (see
    // SearchAsync) so a truncation drops the least-plausible matches first rather than an arbitrary
    // slice. Confirmed 2026-09-16: a folder named "STELLA-CARDO" was correctly indexed but never
    // reachable from search - 2,088 total rows matched that substring across the library (mostly
    // long filenames merely containing it), SQLite returned its first 2000 in undefined order with
    // no ranking, and the 12-character folder name that was actually wanted didn't happen to be in
    // that slice.
    private const int SqlCandidateLimit = 10_000;

    private static readonly JsonFileStore<List<string>> RootsStore = new("search-index-roots.json", () => new List<string>());

    private static Timer? _statusTimer;
    private static int _statusPollInProgress;
    private static bool _started;
    private static bool _nativeReady;
    private static long _lastScansFinished;
    private static long _lastWatcherBatches;
    private static DateTime _lastCountRefreshUtc = DateTime.MinValue;

    // True once the trigram FTS index has been fully populated (a Meta flag persists this). Until
    // then SearchAsync uses the slower LIKE scan.
    private static volatile bool _ftsReady;

    /// Raised whenever scan progress, root list, or entry count changes, so Control Centre's Search
    /// Index section can refresh its status text without polling.
    public static event EventHandler? StatusChanged;

    public static bool IsScanning { get; private set; }

    /// True during the last stretch of a scan, after the walk: building the indexes and search
    /// table for a full rebuild, or removing deleted rows for an incremental rescan.
    public static bool IsFinalizing { get; private set; }

    /// The directory the walk is listing right now (one of several, the walk is parallel), or null
    /// when not scanning.
    public static string? CurrentScanPath { get; private set; }

    /// While scanning: entries walked so far. Otherwise: rows in the index.
    public static int EntryCount { get; private set; }

    /// Write batches waiting for the native writer thread.
    public static int PendingWriteJobs { get; private set; }

    public static DateTimeOffset? LastScanUtc { get; private set; }
    public static IReadOnlyList<string> Roots => RootsStore.Load();

    private static string DbDirectory => Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), "FileExplorerApp");
    private static string DbPath => Path.Combine(DbDirectory, "search-index.db");
    private static string NativeLogPath => Path.Combine(DbDirectory, "fe-index.log");

    /// search-index.db's path, exposed for AdvancedSearchQueryService to open its own read-only
    /// connection against the same file.
    public static string IndexDbPath => DbPath;

    /// Safe to call more than once (e.g. re-enabling the feature mid-session in Preferences after
    /// it was off at launch) - only the first call does anything.
    public static void Start()
    {
        if (_started)
        {
            return;
        }

        _started = true;

        try
        {
            Directory.CreateDirectory(DbDirectory);
            _nativeReady = NativeIndex.Open(DbPath, NativeLogPath);
        }
        catch (Exception ex) when (ex is DllNotFoundException or BadImageFormatException or EntryPointNotFoundException)
        {
            LoggingService.LogWarning("SearchIndexService.Start: fe_index.dll could not be loaded - indexing disabled", ex);
            _nativeReady = false;
        }

        if (!_nativeReady)
        {
            LoggingService.LogWarning("SearchIndexService.Start", new InvalidOperationException("Native index engine failed to open: " + SafeLastError()));
            return;
        }

        RefreshExcludedPathsCache();
        PushExclusions();
        NativeIndex.SetRoots(RootsStore.Load());

        _ftsReady = ReadMeta("FtsBuilt") == "1";
        LastScanUtc = ReadMeta("LastScanUtc") is { } raw && long.TryParse(raw, out var ticks)
            ? new DateTimeOffset(ticks, TimeSpan.Zero)
            : null;
        RefreshEntryCount();

        _statusTimer = new Timer(_ => PollStatus(), null, StatusPollMs, StatusPollMs);
        _ = PeriodicRescanLoopAsync();
    }

    private static string SafeLastError()
    {
        try
        {
            return NativeIndex.LastError();
        }
        catch (Exception)
        {
            return "(unavailable)";
        }
    }

    /// Mirrors the native engine's state into the properties the UI reads, and raises
    /// StatusChanged when something moved. No callbacks cross from native code into .NET.
    private static void PollStatus()
    {
        if (Interlocked.Exchange(ref _statusPollInProgress, 1) == 1)
        {
            return;
        }

        try
        {
            var stats = NativeIndex.GetStats();
            var wasScanning = IsScanning;
            var changed = false;

            IsScanning = stats.IsScanning != 0;
            IsFinalizing = IsScanning && stats.Phase == NativeIndex.PhaseFinalizing;
            PendingWriteJobs = stats.PendingWrites;

            if (IsScanning)
            {
                EntryCount = (int)Math.Min(int.MaxValue, stats.EntriesWalked);
                var current = IsFinalizing ? null : NativeIndex.CurrentPath();
                CurrentScanPath = string.IsNullOrEmpty(current) ? null : current;
                changed = true;
            }
            else
            {
                CurrentScanPath = null;
            }

            if (stats.ScansFinished != _lastScansFinished || (wasScanning && !IsScanning))
            {
                _lastScansFinished = stats.ScansFinished;
                if (stats.LastScanUtcTicks > 0)
                {
                    LastScanUtc = new DateTimeOffset(stats.LastScanUtcTicks, TimeSpan.Zero);
                }

                if (!_ftsReady)
                {
                    _ftsReady = ReadMeta("FtsBuilt") == "1";
                }

                RefreshEntryCount();
                changed = true;
            }
            else if (!IsScanning && stats.WatcherBatches != _lastWatcherBatches && (DateTime.UtcNow - _lastCountRefreshUtc).TotalSeconds >= 15)
            {
                _lastWatcherBatches = stats.WatcherBatches;
                RefreshEntryCount();
                changed = true;
            }

            if (!_ftsReady && !IsScanning && (DateTime.UtcNow - _lastCountRefreshUtc).TotalSeconds >= 15)
            {
                _ftsReady = ReadMeta("FtsBuilt") == "1";
            }

            if (changed)
            {
                StatusChanged?.Invoke(null, EventArgs.Empty);
            }
        }
        catch (Exception ex)
        {
            LoggingService.LogWarning("SearchIndexService.PollStatus", ex);
        }
        finally
        {
            Volatile.Write(ref _statusPollInProgress, 0);
        }
    }

    // ================================================================= roots

    public static void AddRoot(string path)
    {
        var normalized = NormalizeRoot(path);
        var roots = RootsStore.Load();
        if (roots.Any(r => string.Equals(r, normalized, StringComparison.OrdinalIgnoreCase)))
        {
            return;
        }

        roots.Add(normalized);
        RootsStore.Save(roots);
        StatusChanged?.Invoke(null, EventArgs.Empty);

        if (!_nativeReady)
        {
            return;
        }

        NativeIndex.SetRoots(roots);

        // An empty index gets the much faster bulk-load path; otherwise only the new root is
        // walked, leaving every other root's rows untouched.
        _ = NeedsInitialBuild && !IsScanning
            ? RebuildAsync(CancellationToken.None)
            : RebuildRootAsync(normalized, CancellationToken.None);
    }

    public static void RemoveRoot(string path)
    {
        var roots = RootsStore.Load();
        roots.RemoveAll(r => string.Equals(r, path, StringComparison.OrdinalIgnoreCase));
        RootsStore.Save(roots);

        if (_nativeReady)
        {
            NativeIndex.SetRoots(roots);
            _ = Task.Run(() =>
            {
                if (NativeIndex.Exec(("DELETE FROM Entries WHERE RootPath = ?1", new object?[] { path })) < 0)
                {
                    LoggingService.LogWarning("SearchIndexService.RemoveRoot", new InvalidOperationException(SafeLastError()));
                }

                RefreshEntryCount();
                StatusChanged?.Invoke(null, EventArgs.Empty);
            });
        }

        StatusChanged?.Invoke(null, EventArgs.Empty);
    }

    // ================================================================= scans

    /// No scan has ever completed (or the index is empty): use the bulk build. Not just
    /// "EntryCount == 0" - the live watchers can add a row or two before the first scan starts,
    /// which used to push a brand-new index onto the ~3x slower incremental path.
    private static bool NeedsInitialBuild => LastScanUtc is null || EntryCount == 0;

    /// "Rebuild now": a from-scratch rebuild of every configured root. Uses the native bulk path -
    /// rows are loaded into a fresh table with no indexes, the indexes and trigram search table are
    /// then built in one pass each, and the new table is swapped in atomically (search keeps
    /// working against the old one until then). Rows for folders that aren't under any configured
    /// root, and for anything since excluded, don't survive it. Supersedes any scan in flight.
    public static Task RebuildAsync(CancellationToken cancellationToken) =>
        RunScanAsync(() => NativeIndex.ScanFullRebuild(RootsStore.Load()), "RebuildAsync", cancellationToken);

    /// Incremental rescan of one configured root: walks it and writes only the rows that were
    /// added, changed or removed. Other roots are untouched.
    public static Task RebuildRootAsync(string root, CancellationToken cancellationToken) =>
        RunScanAsync(() => NativeIndex.ScanRootsIncremental(new[] { root }), "RebuildRootAsync", cancellationToken);

    /// Incremental rescan of one folder - any folder, not necessarily a configured root - and
    /// everything nested under it ("Index From Here..." on the folder context menu). New rows are
    /// tagged with whichever configured root actually contains the folder (longest matching
    /// prefix), so they stay grouped with that root, or with the folder's own path if it isn't
    /// under any root at all. That second case is a one-off: nothing watches or periodically
    /// rescans it, and the next full "Rebuild now" drops it.
    public static Task RebuildFolderAsync(string folder, CancellationToken cancellationToken)
    {
        var normalizedFolder = folder.TrimEnd('\\', '/');

        var owningRoot = RootsStore.Load()
            .Where(r =>
            {
                var normalizedRoot = r.TrimEnd('\\', '/');
                return string.Equals(normalizedRoot, normalizedFolder, StringComparison.OrdinalIgnoreCase) ||
                       normalizedFolder.StartsWith(normalizedRoot + "\\", StringComparison.OrdinalIgnoreCase);
            })
            .OrderByDescending(r => r.Length)
            .FirstOrDefault() ?? normalizedFolder;

        return RunScanAsync(() => NativeIndex.ScanFolderIncremental(normalizedFolder, owningRoot), "RebuildFolderAsync", cancellationToken);
    }

    private static async Task RunScanAsync(Func<long> start, string source, CancellationToken cancellationToken)
    {
        if (!_nativeReady || (RootsStore.Load().Count == 0 && source != "RebuildFolderAsync"))
        {
            return;
        }

        var id = start();
        if (id <= 0)
        {
            LoggingService.LogWarning($"SearchIndexService.{source}", new InvalidOperationException(SafeLastError()));
            return;
        }

        LoggingService.LogInfo($"SearchIndexService.{source}", $"Started native scan {id}");
        IsScanning = true;
        StatusChanged?.Invoke(null, EventArgs.Empty);

        try
        {
            while (true)
            {
                await Task.Delay(200, cancellationToken).ConfigureAwait(false);
                var status = NativeIndex.GetScanStatus(id);
                if (status == NativeIndex.ScanStatus.Running)
                {
                    continue;
                }

                LoggingService.LogInfo($"SearchIndexService.{source}", $"Native scan {id}: {status}");
                break;
            }
        }
        catch (OperationCanceledException)
        {
            NativeIndex.CancelScan();
        }

        PollStatus();
    }

    private static async Task PeriodicRescanLoopAsync()
    {
        await Task.Delay(TimeSpan.FromSeconds(20)).ConfigureAwait(false);

        while (true)
        {
            var roots = RootsStore.Load();
            if (roots.Count > 0 && !IsScanning &&
                (LastScanUtc is null || DateTimeOffset.UtcNow - LastScanUtc > TimeSpan.FromHours(RescanIntervalHours)))
            {
                LoggingService.LogInfo("SearchIndexService.PeriodicRescanLoopAsync", $"Index stale (LastScanUtc={LastScanUtc:o}) - incremental rescan");

                // Never scanned (or the index is empty): bulk build. Otherwise only the changes.
                await (NeedsInitialBuild
                    ? RebuildAsync(CancellationToken.None)
                    : RunScanAsync(() => NativeIndex.ScanRootsIncremental(roots), "PeriodicRescan", CancellationToken.None)).ConfigureAwait(false);
            }

            await Task.Delay(TimeSpan.FromHours(1)).ConfigureAwait(false);
        }
    }

    // ================================================================= exclusions

    private static readonly string AppStateDir = TrailingSlash(Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), "FileExplorerApp"));
    private static readonly string AppExeDir = TrailingSlash(AppContext.BaseDirectory);

    private static string TrailingSlash(string path) => path.TrimEnd('\\', '/') + "\\";

    // Substrings that mark per-user scratch locations.
    private static readonly string[] ExcludedPathFragments =
    {
        @"\AppData\Local\Temp\", @"\AppData\Local\Packages\", @"\AppData\Local\Microsoft\Windows\INetCache\",
    };

    // OS and tooling folders: pure write churn (a watcher-event firehose) holding nothing worth
    // finding in a search. Excluded from the walk and from watcher updates. Matched as a whole path
    // segment.
    private static readonly string[] ExcludedPathSegments =
    {
        "Windows", "$Recycle.Bin", "$RECYCLE.BIN", "System Volume Information", "$WinREAgent",
        "$SysReset", "Recovery", "PerfLogs", "ProgramData", "Temp", "tmp",
        "Temporary Internet Files", "node_modules", "__pycache__", ".git",
    };

    /// User-configured excluded paths (Control Centre "Exclude from indexing"), read from the
    /// ExcludedPaths table into memory at Start() and after every change, and pushed to the native
    /// engine along with the built-in rules above - the engine applies them during walks and to
    /// watcher events.
    private static volatile string[] _excludedPathsCache = Array.Empty<string>();

    public static IReadOnlyList<string> ExcludedPaths => _excludedPathsCache;

    private static void PushExclusions()
    {
        if (_nativeReady)
        {
            NativeIndex.SetExclusions(new[] { AppStateDir, AppExeDir }, ExcludedPathFragments, ExcludedPathSegments, _excludedPathsCache);
        }
    }

    private static void RefreshExcludedPathsCache()
    {
        try
        {
            using var connection = OpenConnection();
            using var cmd = connection.CreateCommand();
            cmd.CommandText = "SELECT Path FROM ExcludedPaths ORDER BY Path";
            using var reader = cmd.ExecuteReader();

            var list = new List<string>();
            while (reader.Read())
            {
                list.Add(reader.GetString(0));
            }

            _excludedPathsCache = list.ToArray();
        }
        catch (SqliteException ex)
        {
            LoggingService.LogWarning("SearchIndexService.RefreshExcludedPathsCache", ex);
        }
    }

    /// Excludes a folder (and everything under it) from future indexing and watching, and
    /// immediately deletes any rows already in the index under it so it disappears from search
    /// right away. Async and safe to call from a UI-thread click handler.
    public static async Task AddExcludedPathAsync(string path)
    {
        if (!_nativeReady)
        {
            return;
        }

        var normalized = path.TrimEnd('\\', '/');
        var (lo, hi) = SubtreeBounds(normalized);
        var result = await Task.Run(() => NativeIndex.Exec(
            ("INSERT OR IGNORE INTO ExcludedPaths (Path, AddedUtcTicks) VALUES (?1, ?2)", new object?[] { normalized, DateTimeOffset.UtcNow.Ticks }),
            ("DELETE FROM Entries WHERE Path = ?1 OR (Path >= ?2 AND Path < ?3)", new object?[] { normalized, lo, hi }))).ConfigureAwait(true);
        if (result < 0)
        {
            LoggingService.LogWarning("SearchIndexService.AddExcludedPathAsync", new InvalidOperationException(SafeLastError()));
        }

        RefreshExcludedPathsCache();
        PushExclusions();
        RefreshEntryCount();
        StatusChanged?.Invoke(null, EventArgs.Empty);
    }

    public static async Task RemoveExcludedPathAsync(string path)
    {
        if (!_nativeReady)
        {
            return;
        }

        var normalized = path.TrimEnd('\\', '/');
        await Task.Run(() => NativeIndex.Exec(("DELETE FROM ExcludedPaths WHERE Path = ?1", new object?[] { normalized }))).ConfigureAwait(true);
        RefreshExcludedPathsCache();
        PushExclusions();
        StatusChanged?.Invoke(null, EventArgs.Empty);
    }

    /// "This path and everything nested under it" as an index-friendly range: every descendant
    /// sorts between "path\" and "path]" (']' is the character right after '\'). Replaces the old
    /// `Path LIKE 'path\%'`, which can never use the Path index and so scanned the whole table.
    private static (string Low, string High) SubtreeBounds(string path)
    {
        var trimmed = path.TrimEnd('\\', '/');
        return (trimmed + "\\", trimmed + "]");
    }

    // ================================================================= search (reads)

    /// Substring match on filename, then ranked with the same typo-tolerant FuzzyMatcher the per-pane
    /// search uses. Queries of 3+ characters use the trigram FTS index; shorter ones and any FTS
    /// error fall back to a LIKE scan.
    public static async Task<List<SearchIndexEntry>> SearchAsync(string query, int maxResults, CancellationToken cancellationToken, int minRating = 0, bool caseSensitive = false, bool prioritizeFolders = false, string? scopePath = null)
    {
        if (string.IsNullOrWhiteSpace(query))
        {
            return new List<SearchIndexEntry>();
        }

        return await Task.Run(() =>
        {
            var candidates = new List<SearchIndexEntry>();
            var trimmed = query.Trim();

            // "Search From Here" (Alt+F9) - restricts results to scopePath itself plus everything
            // nested under it. Pushed into the SQL WHERE clause (not a post-filter after candidates
            // come back) so a scoped search over a small folder isn't starved by SqlCandidateLimit
            // being spent on name matches elsewhere in a huge index.
            var normalizedScope = scopePath?.TrimEnd('\\', '/');
            const string scopeClause = " AND (Path = @scopePath OR (Path >= @scopeLo AND Path < @scopeHi))";
            var scopeSql = normalizedScope is null ? string.Empty : scopeClause;
            void AddScopeParameters(SqliteCommand cmd)
            {
                if (normalizedScope is not null)
                {
                    var (lo, hi) = SubtreeBounds(normalizedScope);
                    cmd.Parameters.AddWithValue("@scopePath", normalizedScope);
                    cmd.Parameters.AddWithValue("@scopeLo", lo);
                    cmd.Parameters.AddWithValue("@scopeHi", hi);
                }
            }

            static SearchIndexEntry ReadEntry(SqliteDataReader r) => new(
                r.GetString(0), r.GetString(1), r.GetString(2),
                r.GetInt64(3) != 0, r.GetInt64(4),
                new DateTimeOffset(r.GetInt64(5), TimeSpan.Zero));

            using (var connection = OpenConnection())
            {
                void RunLikeScan()
                {
                    candidates.Clear();
                    using var cmd = connection.CreateCommand();
                    cmd.CommandText = "SELECT Path, Name, DirectoryPath, IsDirectory, SizeBytes, ModifiedTicks FROM Entries WHERE Name LIKE @pattern ESCAPE '\\'" + scopeSql + " ORDER BY LENGTH(Name) LIMIT @limit";
                    cmd.Parameters.AddWithValue("@pattern", "%" + EscapeLike(query) + "%");
                    AddScopeParameters(cmd);
                    cmd.Parameters.AddWithValue("@limit", SqlCandidateLimit);

                    using var reader = cmd.ExecuteReader();
                    while (reader.Read())
                    {
                        cancellationToken.ThrowIfCancellationRequested();
                        candidates.Add(ReadEntry(reader));
                    }
                }

                if (_ftsReady && trimmed.Length >= 3)
                {
                    try
                    {
                        using var cmd = connection.CreateCommand();
                        cmd.CommandText = "SELECT e.Path, e.Name, e.DirectoryPath, e.IsDirectory, e.SizeBytes, e.ModifiedTicks " +
                                          "FROM EntriesFts f JOIN Entries e ON e.rowid = f.rowid " +
                                          "WHERE f.Name MATCH @q" + scopeSql + " ORDER BY LENGTH(e.Name) LIMIT @limit";
                        cmd.Parameters.AddWithValue("@q", "\"" + trimmed.Replace("\"", "\"\"") + "\"");
                        AddScopeParameters(cmd);
                        cmd.Parameters.AddWithValue("@limit", SqlCandidateLimit);

                        using var reader = cmd.ExecuteReader();
                        while (reader.Read())
                        {
                            cancellationToken.ThrowIfCancellationRequested();
                            candidates.Add(ReadEntry(reader));
                        }
                    }
                    catch (SqliteException ex)
                    {
                        LoggingService.LogWarning("SearchIndexService.SearchAsync: trigram FTS query failed, falling back to LIKE", ex);
                        RunLikeScan();
                    }
                }
                else
                {
                    RunLikeScan();
                }
            }

            var scored = new List<(SearchIndexEntry Entry, int Score)>();
            foreach (var candidate in candidates)
            {
                if (FuzzyMatcher.TryScore(candidate.Name, query, out var score, caseSensitive))
                {
                    scored.Add((candidate, score));
                }
            }

            // Folder-priority is a stable primary sort key ahead of score, not a separate pass -
            // within "all folders, then all files" each group still ranks by fuzzy-match quality.
            var orderedScored = prioritizeFolders
                ? scored.OrderByDescending(s => s.Entry.IsDirectory).ThenByDescending(s => s.Score)
                : scored.OrderByDescending(s => s.Score);
            var ranked = orderedScored.Select(s => s.Entry);

            if (minRating > 0)
            {
                var byRating = ranked
                    .Select(e => e with { Rating = RatingService.GetEffective(e.Path, e.IsDirectory)?.Value })
                    .Where(e => e.Rating is { } r && r >= minRating - 0.0001);

                return (prioritizeFolders
                        ? byRating.OrderByDescending(e => e.IsDirectory).ThenByDescending(e => e.Rating)
                        : byRating.OrderByDescending(e => e.Rating))
                    .Take(maxResults)
                    .ToList();
            }

            return ranked
                .Take(maxResults)
                .Select(e => e with { Rating = RatingService.GetEffective(e.Path, e.IsDirectory)?.Value })
                .ToList();
        }, cancellationToken).ConfigureAwait(false);
    }

    /// Combined size on disk of the SQLite database plus its WAL/shared-memory sidecar files.
    public static long DatabaseSizeBytes
    {
        get
        {
            long size = 0;
            foreach (var suffix in new[] { "", "-wal", "-shm" })
            {
                var path = DbPath + suffix;
                if (File.Exists(path))
                {
                    size += new FileInfo(path).Length;
                }
            }

            return size;
        }
    }

    /// Entry count per configured root, for Control Centre's Search Index list.
    public static Dictionary<string, int> GetRootEntryCounts()
    {
        var counts = new Dictionary<string, int>(StringComparer.OrdinalIgnoreCase);

        try
        {
            using var connection = OpenConnection();
            using var cmd = connection.CreateCommand();
            cmd.CommandText = "SELECT RootPath, COUNT(*) FROM Entries GROUP BY RootPath";
            using var reader = cmd.ExecuteReader();
            while (reader.Read())
            {
                counts[reader.GetString(0)] = reader.GetInt32(1);
            }
        }
        catch (SqliteException ex)
        {
            LoggingService.LogWarning("SearchIndexService.GetRootEntryCounts", ex);
        }

        return counts;
    }

    /// True when <paramref name="path"/> is one of the configured index roots or sits underneath one.
    public static bool IsPathIndexed(string path)
    {
        var normalized = path.TrimEnd('\\');
        foreach (var root in RootsStore.Load())
        {
            var normalizedRoot = root.TrimEnd('\\');
            if (normalized.Equals(normalizedRoot, StringComparison.OrdinalIgnoreCase) ||
                normalized.StartsWith(normalizedRoot + "\\", StringComparison.OrdinalIgnoreCase))
            {
                return true;
            }
        }

        return false;
    }

    /// Every indexed file at or below <paramref name="path"/>, as (path, size) rows - the raw
    /// material for index-backed duplicate detection. Directories excluded.
    public static List<IndexedFile> GetIndexedFilesUnder(string path)
    {
        var result = new List<IndexedFile>();

        try
        {
            using var connection = OpenConnection();
            using var cmd = connection.CreateCommand();
            cmd.CommandText = "SELECT Path, SizeBytes FROM Entries WHERE IsDirectory = 0 AND (Path = @p OR (Path >= @lo AND Path < @hi))";
            var trimmed = path.TrimEnd('\\');
            var (lo, hi) = SubtreeBounds(trimmed);
            cmd.Parameters.AddWithValue("@p", trimmed);
            cmd.Parameters.AddWithValue("@lo", lo);
            cmd.Parameters.AddWithValue("@hi", hi);

            using var reader = cmd.ExecuteReader();
            while (reader.Read())
            {
                result.Add(new IndexedFile(reader.GetString(0), reader.GetInt64(1)));
            }
        }
        catch (SqliteException ex)
        {
            LoggingService.LogWarning("SearchIndexService.GetIndexedFilesUnder", ex);
        }

        return result;
    }

    private static void RefreshEntryCount()
    {
        _lastCountRefreshUtc = DateTime.UtcNow;
        try
        {
            using var connection = OpenConnection();
            using var cmd = connection.CreateCommand();
            cmd.CommandText = "SELECT COUNT(*) FROM Entries";
            EntryCount = Convert.ToInt32(cmd.ExecuteScalar());
        }
        catch (SqliteException ex)
        {
            LoggingService.LogWarning("SearchIndexService.RefreshEntryCount", ex);
        }
    }

    // ================================================================= SQLite plumbing (reads)

    /// A short-lived connection for reads. The native engine created the file (and owns the
    /// schema and all writes), so this never sets journal_mode or touches the schema.
    private static SqliteConnection OpenConnection()
    {
        var connection = new SqliteConnection($"Data Source={DbPath}");
        connection.Open();

        using var pragma = connection.CreateCommand();
        pragma.CommandText = "PRAGMA busy_timeout=15000;";
        pragma.ExecuteNonQuery();

        return connection;
    }

    private static string? ReadMeta(string key)
    {
        try
        {
            using var connection = OpenConnection();
            using var cmd = connection.CreateCommand();
            cmd.CommandText = "SELECT Value FROM Meta WHERE Key = @k";
            cmd.Parameters.AddWithValue("@k", key);
            return cmd.ExecuteScalar() as string;
        }
        catch (SqliteException)
        {
            return null;
        }
    }

    /// Stops the native watchers and cancels any scan - called when the main window closes.
    public static void Shutdown()
    {
        if (_nativeReady)
        {
            _statusTimer?.Dispose();
            NativeIndex.Shutdown();
        }
    }

    private static string NormalizeRoot(string path)
    {
        var trimmed = path.TrimEnd('\\');
        return trimmed.Length == 2 && trimmed[1] == ':' ? trimmed + "\\" : trimmed;
    }

    private static string EscapeLike(string value) =>
        value.Replace("\\", "\\\\").Replace("%", "\\%").Replace("_", "\\_");
}
