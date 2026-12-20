using System.Diagnostics;
using System.Text.Json;

namespace FileExplorer.Services;

public enum LinkPasteKind
{
    Junction,
    SymbolicLink,
}

public sealed record LinkPasteOutcome(IReadOnlyList<string> Created, IReadOnlyList<string> Errors);

/// "Paste Advanced" > Paste as Junction / Paste as Symbolic Link: for every copied item, creates a
/// link in the destination folder (named after the item, made unique like a normal paste) that
/// points back at the original.
///
/// Junctions never need elevation, so they're created in-process (via ReparsePointService).
/// Symbolic links need either Developer Mode or an elevated token. They're tried in-process first;
/// any that fail for lack of privilege are handed to a one-shot elevated copy of this same exe
/// (`docket.exe --create-symlinks <request.json>`, run before any window or service starts - see
/// App.OnLaunched), so the user gets a single UAC prompt for that one paste instead of having to run
/// the whole app as Administrator (which would also break drag/drop from a non-elevated Explorer).
public static class LinkPasteService
{
    public const string ElevatedSwitch = "--create-symlinks";

    private const int ErrorPrivilegeNotHeld = 1314;
    private const int ErrorCancelled = 1223;

    private sealed record LinkRequest(string LinkPath, string TargetPath, bool TargetIsDirectory);

    private sealed record ElevatedResult(string LinkPath, string? Error);

    /// What a paste would link, honouring the junction rule (folders only). Used to enable/disable
    /// the menu entries.
    public static bool HasLinkableItems(IReadOnlyList<string> sources, LinkPasteKind kind) =>
        kind == LinkPasteKind.Junction ? sources.Any(Directory.Exists) : sources.Any(s => Directory.Exists(s) || File.Exists(s));

    public static async Task<LinkPasteOutcome> CreateLinksAsync(IReadOnlyList<string> sources, string destination, LinkPasteKind kind)
    {
        var created = new List<string>();
        var errors = new List<string>();
        var reserved = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
        var requests = new List<LinkRequest>();

        foreach (var source in sources)
        {
            var name = Path.GetFileName(source.TrimEnd(Path.DirectorySeparatorChar, Path.AltDirectorySeparatorChar));
            var isDirectory = Directory.Exists(source);

            if (!isDirectory && !File.Exists(source))
            {
                errors.Add($"{name}: the original no longer exists.");
                continue;
            }

            if (kind == LinkPasteKind.Junction && !isDirectory)
            {
                errors.Add($"{name}: junctions can only point at folders - use Paste as Symbolic Link for files.");
                continue;
            }

            if (isDirectory && IsSameOrInside(destination, source))
            {
                // A link to a folder placed inside that same folder makes an endless loop for every
                // recursive walk (search index, folder size, copy).
                errors.Add($"{name}: can't put a link to a folder inside that folder.");
                continue;
            }

            var linkPath = FileOperationService.MakeUniqueDestination(Path.Combine(destination, name), reserved);
            reserved.Add(linkPath);
            requests.Add(new LinkRequest(linkPath, Path.GetFullPath(source), isDirectory));
        }

        var needsElevation = new List<LinkRequest>();

        foreach (var request in requests)
        {
            if (kind == LinkPasteKind.Junction)
            {
                var result = await ReparsePointService.CreateJunctionAsync(request.LinkPath, request.TargetPath).ConfigureAwait(false);
                if (result.Success)
                {
                    created.Add(request.LinkPath);
                }
                else
                {
                    errors.Add($"{Path.GetFileName(request.LinkPath)}: {result.ErrorMessage}");
                }

                continue;
            }

            var error = TryCreateSymbolicLink(request, out var privilegeMissing);
            if (error is null)
            {
                created.Add(request.LinkPath);
            }
            else if (privilegeMissing)
            {
                needsElevation.Add(request);
            }
            else
            {
                errors.Add($"{Path.GetFileName(request.LinkPath)}: {error}");
            }
        }

        if (needsElevation.Count > 0)
        {
            await CreateElevatedAsync(needsElevation, created, errors).ConfigureAwait(false);
        }

        return new LinkPasteOutcome(created, errors);
    }

    public static bool DetectElevatedLaunch(string[] args, out string requestFile)
    {
        var index = Array.FindIndex(args, a => string.Equals(a, ElevatedSwitch, StringComparison.OrdinalIgnoreCase));
        requestFile = index >= 0 && index + 1 < args.Length ? args[index + 1] : string.Empty;
        return index >= 0 && requestFile.Length > 0;
    }

    /// Runs inside the elevated helper process: creates every requested symbolic link and writes the
    /// per-link outcome next to the request file for the non-elevated app to read back.
    public static void RunElevated(string requestFile)
    {
        var results = new List<ElevatedResult>();

        try
        {
            var requests = JsonSerializer.Deserialize<List<LinkRequest>>(File.ReadAllText(requestFile)) ?? new List<LinkRequest>();
            foreach (var request in requests)
            {
                results.Add(new ElevatedResult(request.LinkPath, TryCreateSymbolicLink(request, out _)));
            }
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException or JsonException)
        {
            results.Add(new ElevatedResult(string.Empty, ex.Message));
        }

        try
        {
            File.WriteAllText(ResultFileFor(requestFile), JsonSerializer.Serialize(results));
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
        {
            LoggingService.LogWarning("LinkPasteService.RunElevated", ex);
        }
    }

    private static async Task CreateElevatedAsync(List<LinkRequest> requests, List<string> created, List<string> errors)
    {
        var folder = Path.Combine(Path.GetTempPath(), "DocketLinks");
        Directory.CreateDirectory(folder);
        var requestFile = Path.Combine(folder, $"{Guid.NewGuid():N}.json");
        var resultFile = ResultFileFor(requestFile);

        try
        {
            await File.WriteAllTextAsync(requestFile, JsonSerializer.Serialize(requests)).ConfigureAwait(false);

            var psi = new ProcessStartInfo(Environment.ProcessPath!, $"{ElevatedSwitch} \"{requestFile}\"")
            {
                UseShellExecute = true,
                Verb = "runas",
                WindowStyle = ProcessWindowStyle.Hidden,
            };

            using (var process = Process.Start(psi))
            {
                if (process is not null)
                {
                    await process.WaitForExitAsync().ConfigureAwait(false);
                }
            }

            if (!File.Exists(resultFile))
            {
                errors.AddRange(requests.Select(r => $"{Path.GetFileName(r.LinkPath)}: the administrator helper didn't report back."));
                return;
            }

            var results = JsonSerializer.Deserialize<List<ElevatedResult>>(await File.ReadAllTextAsync(resultFile).ConfigureAwait(false)) ?? new List<ElevatedResult>();
            foreach (var result in results)
            {
                if (result.Error is null)
                {
                    created.Add(result.LinkPath);
                }
                else
                {
                    errors.Add($"{Path.GetFileName(result.LinkPath)}: {result.Error}");
                }
            }
        }
        catch (System.ComponentModel.Win32Exception ex) when (ex.NativeErrorCode == ErrorCancelled)
        {
            errors.Add("Symbolic links need administrator rights (or Developer Mode), and the administrator prompt was cancelled.");
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException or JsonException or System.ComponentModel.Win32Exception)
        {
            errors.Add(ex.Message);
        }
        finally
        {
            TryDelete(requestFile);
            TryDelete(resultFile);
        }
    }

    /// Null on success. privilegeMissing is set when the only problem is the missing
    /// SeCreateSymbolicLinkPrivilege (not elevated, Developer Mode off) - worth retrying elevated.
    private static string? TryCreateSymbolicLink(LinkRequest request, out bool privilegeMissing)
    {
        privilegeMissing = false;

        try
        {
            if (request.TargetIsDirectory)
            {
                Directory.CreateSymbolicLink(request.LinkPath, request.TargetPath);
            }
            else
            {
                File.CreateSymbolicLink(request.LinkPath, request.TargetPath);
            }

            return null;
        }
        catch (UnauthorizedAccessException ex)
        {
            privilegeMissing = true;
            return ex.Message;
        }
        catch (IOException ex) when ((ex.HResult & 0xFFFF) == ErrorPrivilegeNotHeld)
        {
            privilegeMissing = true;
            return ex.Message;
        }
        catch (Exception ex) when (ex is IOException or ArgumentException)
        {
            return ex.Message;
        }
    }

    private static bool IsSameOrInside(string path, string folder)
    {
        var p = Path.GetFullPath(path).TrimEnd(Path.DirectorySeparatorChar) + Path.DirectorySeparatorChar;
        var f = Path.GetFullPath(folder).TrimEnd(Path.DirectorySeparatorChar) + Path.DirectorySeparatorChar;
        return p.StartsWith(f, StringComparison.OrdinalIgnoreCase);
    }

    private static string ResultFileFor(string requestFile) => Path.ChangeExtension(requestFile, ".result.json");

    private static void TryDelete(string path)
    {
        try
        {
            File.Delete(path);
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
        {
            // best effort - it's a temp file
        }
    }
}
