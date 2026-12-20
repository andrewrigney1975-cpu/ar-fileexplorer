using FileExplorer.Services;
using Microsoft.Win32;

namespace FileExplorer.Tests;

[System.Runtime.Versioning.SupportedOSPlatform("windows")]
public sealed class LinkPasteServiceTests : IDisposable
{
    private readonly string _root = Path.Combine(Path.GetTempPath(), "LinkPasteTests_" + Guid.NewGuid().ToString("N"));
    private readonly string _source;
    private readonly string _destination;

    public LinkPasteServiceTests()
    {
        _source = Directory.CreateDirectory(Path.Combine(_root, "src")).FullName;
        _destination = Directory.CreateDirectory(Path.Combine(_root, "dest")).FullName;
    }

    public void Dispose()
    {
        // Delete links first (non-recursively) so cleanup never descends through them.
        foreach (var entry in Directory.EnumerateFileSystemEntries(_destination))
        {
            if (Directory.Exists(entry))
            {
                Directory.Delete(entry, recursive: false);
            }
            else
            {
                File.Delete(entry);
            }
        }

        Directory.Delete(_root, recursive: true);
    }

    [Fact]
    public async Task Junction_ToFolder_IsCreatedAndPointsAtOriginal()
    {
        var folder = Directory.CreateDirectory(Path.Combine(_source, "Photos")).FullName;

        var outcome = await LinkPasteService.CreateLinksAsync(new[] { folder }, _destination, LinkPasteKind.Junction);

        Assert.Empty(outcome.Errors);
        var link = Assert.Single(outcome.Created);
        Assert.Equal(Path.Combine(_destination, "Photos"), link);
        Assert.Equal(ReparsePointKind.Junction, ReparsePointService.GetKind(link));
        Assert.Equal(folder, ReparsePointService.TryGetLinkTarget(link));
    }

    [Fact]
    public async Task Junction_ToFile_IsRejectedWithoutCreatingAnything()
    {
        var file = Path.Combine(_source, "a.txt");
        File.WriteAllText(file, "x");

        var outcome = await LinkPasteService.CreateLinksAsync(new[] { file }, _destination, LinkPasteKind.Junction);

        Assert.Empty(outcome.Created);
        Assert.Contains("only point at folders", Assert.Single(outcome.Errors));
        Assert.Empty(Directory.EnumerateFileSystemEntries(_destination));
    }

    [Fact]
    public async Task Link_InsideTheFolderItPointsAt_IsRejected()
    {
        var folder = Directory.CreateDirectory(Path.Combine(_source, "Loop")).FullName;

        var outcome = await LinkPasteService.CreateLinksAsync(new[] { folder }, folder, LinkPasteKind.Junction);

        Assert.Empty(outcome.Created);
        Assert.Single(outcome.Errors);
    }

    [Fact]
    public async Task Junction_NameClash_GetsAUniqueName()
    {
        var folder = Directory.CreateDirectory(Path.Combine(_source, "Docs")).FullName;
        Directory.CreateDirectory(Path.Combine(_destination, "Docs"));

        var outcome = await LinkPasteService.CreateLinksAsync(new[] { folder }, _destination, LinkPasteKind.Junction);

        var link = Assert.Single(outcome.Created);
        Assert.NotEqual(Path.Combine(_destination, "Docs"), link);
        Assert.Equal(ReparsePointKind.Junction, ReparsePointService.GetKind(link));
    }

    [Fact]
    public async Task SymbolicLink_ToFileAndFolder_AreCreated()
    {
        // Without Developer Mode or elevation the service would relaunch the *test host* elevated,
        // so only run where symbolic links can be made in-process.
        if (!CanCreateSymbolicLinksInProcess())
        {
            return;
        }

        var file = Path.Combine(_source, "notes.txt");
        File.WriteAllText(file, "x");
        var folder = Directory.CreateDirectory(Path.Combine(_source, "Music")).FullName;

        var outcome = await LinkPasteService.CreateLinksAsync(new[] { file, folder }, _destination, LinkPasteKind.SymbolicLink);

        Assert.Empty(outcome.Errors);
        Assert.Equal(2, outcome.Created.Count);
        Assert.All(outcome.Created, link => Assert.Equal(ReparsePointKind.SymbolicLink, ReparsePointService.GetKind(link)));
        Assert.Equal("x", File.ReadAllText(Path.Combine(_destination, "notes.txt")));
    }

    [Fact]
    public void HasLinkableItems_JunctionNeedsAFolder()
    {
        var file = Path.Combine(_source, "only.txt");
        File.WriteAllText(file, "x");

        Assert.False(LinkPasteService.HasLinkableItems(new[] { file }, LinkPasteKind.Junction));
        Assert.True(LinkPasteService.HasLinkableItems(new[] { file }, LinkPasteKind.SymbolicLink));
        Assert.True(LinkPasteService.HasLinkableItems(new[] { file, _source }, LinkPasteKind.Junction));
    }

    private static bool CanCreateSymbolicLinksInProcess()
    {
        using var key = Registry.LocalMachine.OpenSubKey(@"SOFTWARE\Microsoft\Windows\CurrentVersion\AppModelUnlock");
        if (key?.GetValue("AllowDevelopmentWithoutDevLicense") is int devMode && devMode == 1)
        {
            return true;
        }

        using var identity = System.Security.Principal.WindowsIdentity.GetCurrent();
        return new System.Security.Principal.WindowsPrincipal(identity).IsInRole(System.Security.Principal.WindowsBuiltInRole.Administrator);
    }
}
