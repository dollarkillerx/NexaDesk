using Avalonia;
using Avalonia.Controls;

namespace NexaDesk.Views;

/// <summary>The latency HUD: kept at the session window's top left, passing clicks through to the video.</summary>
public partial class HudWindow : Window
{
    Window? _session;

    public HudWindow()
    {
        InitializeComponent();
        Opened += (_, _) =>
        {
            MacWindows.IgnoreMouse(this);
            Place();
        };
        Closed += (_, _) => Unfollow();
    }

    void OnSessionPositionChanged(object? sender, PixelPointEventArgs e) => Place();
    void OnSessionResized(object? sender, WindowResizedEventArgs e) => Place();
    void OnSessionClosing(object? sender, WindowClosingEventArgs e) => Unfollow();
    void OnSessionClosed(object? sender, EventArgs e) => Unfollow();

    public void Follow(Window session)
    {
        Unfollow();
        _session = session;
        session.PositionChanged += OnSessionPositionChanged;
        session.Resized += OnSessionResized;
        session.Closing += OnSessionClosing;
        session.Closed += OnSessionClosed;
    }

    void Unfollow()
    {
        if (_session is not { } session) return;
        _session = null;
        session.PositionChanged -= OnSessionPositionChanged;
        session.Resized -= OnSessionResized;
        session.Closing -= OnSessionClosing;
        session.Closed -= OnSessionClosed;
    }

    public void Place()
    {
        if (_session == null) return;
        var s = _session.DesktopScaling;
        // Below the toolbar, which sits at the top centre.
        Position = new PixelPoint(_session.Position.X + (int)(12 * s), _session.Position.Y + (int)(96 * s));
    }
}
