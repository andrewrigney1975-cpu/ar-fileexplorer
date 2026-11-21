using FileExplorer.ViewModels;
using Jint;
using Jint.Runtime;
using Microsoft.Extensions.DependencyInjection;
using Microsoft.UI.Dispatching;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;

namespace FileExplorer.Services;

public sealed record ScriptRunResult(bool Success, string? Error, IReadOnlyList<string> Log);

/// Plain interop shape handed to scripts for a file/folder - deliberately not the app's real
/// FileSystemItem, which carries ObservableObject/UI-thread-bound state that has no business
/// crossing the script boundary.
public sealed class ScriptFileItem
{
    public string Name { get; init; } = string.Empty;
    public string FullPath { get; init; } = string.Empty;
    public bool IsDirectory { get; init; }
    public long Size { get; init; }
    public string Extension { get; init; } = string.Empty;
}

/// Runs a user script in a fresh Jint engine bound to a small, curated API surface. Scripts run
/// off the UI thread so blocking calls like prompt()/confirm() can dispatch a ContentDialog to the
/// UI thread and wait on it without deadlocking.
public static class ScriptEngineService
{
    // The timeout scales with the work handed to the script: a fixed 180s was fine for a handful of
    // files but killed "Run Action..." on big selections/folders part-way through. Each target path
    // counts as one item, and a target folder also counts its immediate children (one level only -
    // folder actions like DeleteFilesInFolder operate on a folder's contents).
    private const int MinTimeoutSeconds = 180;
    private const int BaseTimeoutSeconds = 60;
    private const int SecondsPerItem = 2;
    private const int MaxTimeoutSeconds = 4 * 60 * 60;

    private const int MinMaxStatements = 2_000_000;
    private const int StatementsPerItem = 10_000;
    private const int MaxMaxStatements = 500_000_000;

    internal static TimeSpan TimeoutFor(int itemCount) =>
        TimeSpan.FromSeconds(Math.Clamp(BaseTimeoutSeconds + (long)SecondsPerItem * itemCount, MinTimeoutSeconds, MaxTimeoutSeconds));

    private static int MaxStatementsFor(int itemCount) =>
        (int)Math.Clamp((long)StatementsPerItem * itemCount, MinMaxStatements, MaxMaxStatements);

    private static int CountWorkItems(IEnumerable<string> paths)
    {
        var count = 0;
        foreach (var path in paths)
        {
            count++;
            try
            {
                if (Directory.Exists(path))
                {
                    count += Directory.EnumerateFileSystemEntries(path, "*", new EnumerationOptions
                    {
                        RecurseSubdirectories = false,
                        IgnoreInaccessible = true,
                    }).Count();
                }
            }
            catch (Exception ex) when (ex is IOException or UnauthorizedAccessException or System.Security.SecurityException)
            {
                // unreadable folder - it still counts as the one item itself
            }
        }

        return count;
    }

    public static async Task<ScriptRunResult> RunAsync(
        string code,
        PaneViewModel? activePane,
        MainViewModel mainViewModel,
        DispatcherQueue dispatcher,
        XamlRoot xamlRoot,
        IReadOnlyList<string>? addedFilePaths = null,
        IReadOnlyList<string>? explicitSelectionPaths = null)
    {
        var log = new List<string>();

        // Snapshot the target paths on the calling (UI) thread - the live pane selection is UI-bound.
        // Priority mirrors what the script actually sees: an explicit "Run Action..." set, else the
        // newly-added files of a folder-watch trigger, else the pane's current selection.
        var targetPaths = explicitSelectionPaths?.ToList()
            ?? (addedFilePaths is { Count: > 0 } ? addedFilePaths.ToList() : null)
            ?? (activePane is null
                ? new List<string>()
                : activePane.SelectedItems.Count > 0
                    ? activePane.SelectedItems.Select(i => i.FullPath).ToList()
                    : activePane.SelectedItem is { } single ? new List<string> { single.FullPath } : new List<string>());

        try
        {
            await Task.Run(() =>
            {
                var itemCount = CountWorkItems(targetPaths);
                var engine = new Engine(options =>
                {
                    options.TimeoutInterval(TimeoutFor(itemCount));
                    options.MaxStatements(MaxStatementsFor(itemCount));
                });

                BindApi(engine, activePane, mainViewModel, dispatcher, xamlRoot, log, addedFilePaths, explicitSelectionPaths);

                engine.Execute(code);
            });

            return new ScriptRunResult(true, null, log);
        }
        catch (JavaScriptException ex)
        {
            return new ScriptRunResult(false, ex.Message, log);
        }
        catch (Exception ex) when (ex is not OperationCanceledException)
        {
            return new ScriptRunResult(false, ex.Message, log);
        }
    }

    private static void BindApi(
        Engine engine,
        PaneViewModel? activePane,
        MainViewModel mainViewModel,
        DispatcherQueue dispatcher,
        XamlRoot xamlRoot,
        List<string> log,
        IReadOnlyList<string>? addedFilePaths,
        IReadOnlyList<string>? explicitSelectionPaths = null)
    {
        engine.SetValue("currentPath", activePane?.CurrentPath ?? string.Empty);

        engine.SetValue("addedFiles", (addedFilePaths ?? Array.Empty<string>())
            .Where(p => !Helpers.AppInternalFiles.IsInternal(p))
            .Select(ToScriptItem)
            .ToList());

        engine.SetValue("selection", new Func<List<ScriptFileItem>>(() =>
        {
            // An explicit set (e.g. the "Run Action..." context menu) wins over the live pane selection.
            if (explicitSelectionPaths is not null)
            {
                return explicitSelectionPaths.Select(ToScriptItem).ToList();
            }

            if (activePane is null)
            {
                return new List<ScriptFileItem>();
            }

            var items = activePane.SelectedItems.Count > 0
                ? activePane.SelectedItems
                : activePane.SelectedItem is { } single ? new List<Models.FileSystemItem> { single } : new List<Models.FileSystemItem>();

            return items.Select(ToScriptItem).ToList();
        }));

        engine.SetValue("listFiles", new Func<string, List<ScriptFileItem>>(path =>
            App.Services.GetRequiredService<IFileSystemService>().GetItems(path).Select(ToScriptItem).ToList()));

        engine.SetValue("exists", new Func<string, bool>(path => File.Exists(path) || Directory.Exists(path)));

        engine.SetValue("readText", new Func<string, string>(File.ReadAllText));

        engine.SetValue("writeText", new Action<string, string>(File.WriteAllText));

        engine.SetValue("createFolder", new Action<string>(path => Directory.CreateDirectory(path)));

        engine.SetValue("rename", new Action<string, string>((path, newName) =>
        {
            if (Helpers.AppInternalFiles.IsInternal(path))
            {
                log.Add($"Skipped app-internal file: {Path.GetFileName(path)}");
                return;
            }

            var destination = Path.Combine(Path.GetDirectoryName(path)!, newName);
            if (Directory.Exists(path))
            {
                Directory.Move(path, destination);
            }
            else if (File.Exists(path))
            {
                File.Move(path, destination);
            }
        }));

        engine.SetValue("copyTo", new Action<string, string>((path, destFolder) =>
        {
            var destination = FileOperationService.MakeUniqueDestination(
                Path.Combine(destFolder, Path.GetFileName(path.TrimEnd(Path.DirectorySeparatorChar))));

            if (Directory.Exists(path))
            {
                CopyDirectory(path, destination);
            }
            else if (File.Exists(path))
            {
                Directory.CreateDirectory(destFolder);
                File.Copy(path, destination);
            }
        }));

        engine.SetValue("moveTo", new Action<string, string>((path, destFolder) =>
        {
            if (Helpers.AppInternalFiles.IsInternal(path))
            {
                log.Add($"Skipped app-internal file: {Path.GetFileName(path)}");
                return;
            }

            var destination = FileOperationService.MakeUniqueDestination(
                Path.Combine(destFolder, Path.GetFileName(path.TrimEnd(Path.DirectorySeparatorChar))));

            if (Directory.Exists(path))
            {
                // Directory.Move throws IOException ("Source and destination path must have
                // identical roots") across drive letters - unlike File.Move, it has no built-in
                // cross-volume fallback. Reuse the same copy-then-delete CopyDirectory already
                // uses for copyTo.
                if (FileOperationService.SameDrive(path, destination))
                {
                    Directory.Move(path, destination);
                }
                else
                {
                    CopyDirectory(path, destination);
                    Directory.Delete(path, recursive: true);
                }
            }
            else if (File.Exists(path))
            {
                Directory.CreateDirectory(destFolder);
                File.Move(path, destination);
            }
        }));

        engine.SetValue("deleteItem", new Action<string, bool>((path, permanent) => DeleteOne(path, permanent)));

        engine.SetValue("log", new Action<object>(message => log.Add(message?.ToString() ?? "null")));

        engine.SetValue("notify", new Action<string, string>((title, message) =>
            dispatcher.TryEnqueue(() => NotificationService.Show(title, message))));

        engine.SetValue("refresh", new Action(() =>
            dispatcher.TryEnqueue(() => mainViewModel.RefreshAllPanes())));

        engine.SetValue("prompt", new Func<string, string, string?>((message, defaultValue) =>
        {
            var tcs = new TaskCompletionSource<string?>();

            dispatcher.TryEnqueue(async () =>
            {
                var input = new TextBox { Text = defaultValue ?? string.Empty };
                var dialog = new ContentDialog
                {
                    Title = "Script Input",
                    Content = new StackPanel { Spacing = 8, Children = { new TextBlock { Text = message, TextWrapping = TextWrapping.Wrap }, input } },
                    PrimaryButtonText = "OK",
                    CloseButtonText = "Cancel",
                    DefaultButton = ContentDialogButton.Primary,
                    XamlRoot = xamlRoot,
                };

                var result = await dialog.ShowAsync();
                tcs.SetResult(result == ContentDialogResult.Primary ? input.Text : null);
            });

            return tcs.Task.GetAwaiter().GetResult();
        }));

        engine.SetValue("confirm", new Func<string, bool>(message =>
        {
            var tcs = new TaskCompletionSource<bool>();

            dispatcher.TryEnqueue(async () =>
            {
                var dialog = new ContentDialog
                {
                    Title = "Script Confirmation",
                    Content = message,
                    PrimaryButtonText = "Yes",
                    CloseButtonText = "No",
                    DefaultButton = ContentDialogButton.Close,
                    XamlRoot = xamlRoot,
                };

                tcs.SetResult(await dialog.ShowAsync() == ContentDialogResult.Primary);
            });

            return tcs.Task.GetAwaiter().GetResult();
        }));
    }

    private static ScriptFileItem ToScriptItem(string path)
    {
        var isDirectory = Directory.Exists(path);
        var name = Path.GetFileName(path.TrimEnd(Path.DirectorySeparatorChar));

        if (isDirectory)
        {
            return new ScriptFileItem { Name = name, FullPath = path, IsDirectory = true };
        }

        var info = new FileInfo(path);
        return new ScriptFileItem
        {
            Name = name,
            FullPath = path,
            IsDirectory = false,
            Size = info.Exists ? info.Length : 0,
            Extension = info.Extension,
        };
    }

    private static ScriptFileItem ToScriptItem(Models.FileSystemItem item) => new()
    {
        Name = item.Name,
        FullPath = item.FullPath,
        IsDirectory = item.IsDirectory,
        Size = item.SizeBytes,
        Extension = item.Extension,
    };

    private static void CopyDirectory(string source, string destination)
    {
        Directory.CreateDirectory(destination);
        foreach (var file in Directory.EnumerateFiles(source, "*", SearchOption.AllDirectories))
        {
            var relative = Path.GetRelativePath(source, file);
            var target = Path.Combine(destination, relative);
            Directory.CreateDirectory(Path.GetDirectoryName(target)!);
            File.Copy(file, target);
        }
    }

    private static void DeleteOne(string path, bool permanent)
    {
        var isDirectory = Directory.Exists(path);

        if (permanent)
        {
            if (isDirectory)
            {
                Directory.Delete(path, recursive: true);
            }
            else if (File.Exists(path))
            {
                File.Delete(path);
            }

            return;
        }

        if (isDirectory)
        {
            Microsoft.VisualBasic.FileIO.FileSystem.DeleteDirectory(
                path,
                Microsoft.VisualBasic.FileIO.UIOption.OnlyErrorDialogs,
                Microsoft.VisualBasic.FileIO.RecycleOption.SendToRecycleBin);
        }
        else if (File.Exists(path))
        {
            Microsoft.VisualBasic.FileIO.FileSystem.DeleteFile(
                path,
                Microsoft.VisualBasic.FileIO.UIOption.OnlyErrorDialogs,
                Microsoft.VisualBasic.FileIO.RecycleOption.SendToRecycleBin);
        }
    }
}
