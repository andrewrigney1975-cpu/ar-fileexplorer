using System.Runtime.InteropServices;
using FileExplorer.Services;

namespace FileExplorer.Helpers;

/// Saves/restores the main window's size, position and maximized state via Win32
/// Get/SetWindowPlacement rather than AppWindow.Position/Size: the placement's rcNormalPosition is
/// the *restored* rectangle even while the window is maximized, so closing maximized and later
/// un-maximizing lands back where the user had it, exactly like Explorer.
public static class WindowPlacementHelper
{
    private const int SwShowNormal = 1;
    private const int SwShowMinimized = 2;
    private const int SwShowMaximized = 3;
    private const uint MonitorDefaultToNull = 0;
    private const int MinWidth = 400;
    private const int MinHeight = 300;

    public static WindowBounds? Capture(IntPtr hwnd)
    {
        var placement = new WINDOWPLACEMENT { length = Marshal.SizeOf<WINDOWPLACEMENT>() };
        if (!GetWindowPlacement(hwnd, ref placement))
        {
            return null;
        }

        var r = placement.rcNormalPosition;
        if (r.Right - r.Left < MinWidth || r.Bottom - r.Top < MinHeight)
        {
            return null;
        }

        // Closing while minimized: restore to whatever it was before minimizing.
        var maximized = placement.showCmd == SwShowMaximized
            || (placement.showCmd == SwShowMinimized && (placement.flags & 0x2 /* WPF_RESTORETOMAXIMIZED */) != 0);

        return new WindowBounds(r.Left, r.Top, r.Right - r.Left, r.Bottom - r.Top, maximized);
    }

    /// Ignores saved bounds that would put the window entirely off every current monitor (e.g. it
    /// was last closed on a display that's since been unplugged) - the default placement is used.
    public static void Apply(IntPtr hwnd, WindowBounds? bounds)
    {
        if (bounds is null || bounds.Width < MinWidth || bounds.Height < MinHeight)
        {
            return;
        }

        var rect = new RECT { Left = bounds.X, Top = bounds.Y, Right = bounds.X + bounds.Width, Bottom = bounds.Y + bounds.Height };
        if (MonitorFromRect(ref rect, MonitorDefaultToNull) == IntPtr.Zero)
        {
            return;
        }

        var placement = new WINDOWPLACEMENT
        {
            length = Marshal.SizeOf<WINDOWPLACEMENT>(),
            showCmd = bounds.Maximized ? SwShowMaximized : SwShowNormal,
            rcNormalPosition = rect,
        };
        SetWindowPlacement(hwnd, ref placement);
    }

    [DllImport("user32.dll", SetLastError = true)]
    private static extern bool GetWindowPlacement(IntPtr hWnd, ref WINDOWPLACEMENT lpwndpl);

    [DllImport("user32.dll", SetLastError = true)]
    private static extern bool SetWindowPlacement(IntPtr hWnd, ref WINDOWPLACEMENT lpwndpl);

    [DllImport("user32.dll")]
    private static extern IntPtr MonitorFromRect(ref RECT lprc, uint dwFlags);

    [StructLayout(LayoutKind.Sequential)]
    private struct RECT
    {
        public int Left, Top, Right, Bottom;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct POINT
    {
        public int X, Y;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct WINDOWPLACEMENT
    {
        public int length;
        public int flags;
        public int showCmd;
        public POINT ptMinPosition;
        public POINT ptMaxPosition;
        public RECT rcNormalPosition;
    }
}
