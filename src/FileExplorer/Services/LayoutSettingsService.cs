namespace FileExplorer.Services;

public sealed record LayoutState(double? PreviewWidth, bool TerminalOpen, bool PreviewOpen = true, double? RailWidth = null, WindowBounds? Window = null);

/// The main window's restored (non-maximized) rectangle in physical pixels, plus whether it was
/// maximized - see WindowPlacementHelper.
public sealed record WindowBounds(int X, int Y, int Width, int Height, bool Maximized);

/// Persists simple window-layout preferences (preview pane width/open state, terminal drawer
/// open/closed, left-rail width, window size/position) between sessions.
public static class LayoutSettingsService
{
    private static readonly JsonFileStore<LayoutState> Store = new("layout.json", () => new LayoutState(null, false));

    public static LayoutState Load() => Store.Load();

    public static void Save(LayoutState state) => Store.Save(state);
}
