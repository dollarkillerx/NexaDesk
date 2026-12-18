using Avalonia;
using Avalonia.Controls;
using Avalonia.Input;
using NexaDesk.ViewModels;

namespace NexaDesk.Views;

/// <summary>
/// A secondary monitor window sharing the parent session's connection (`StreamId >= 1`).
/// Closing this window closes only its stream slot, leaving the primary session alive.
/// </summary>
public partial class SecondarySessionWindow : Window
{
    public SecondarySessionWindow()
    {
        InitializeComponent();
        Activated += (_, _) =>
        {
            if (Vm is { } vm) vm.Parent.OnStreamWindowActivated(vm.StreamId);
        };
        Deactivated += (_, _) =>
        {
            if (Vm is { } vm) vm.Parent.OnStreamWindowDeactivated(vm.StreamId);
        };
        Closing += (_, _) => Vm?.OnWindowClosing();
        AddHandler(PointerMovedEvent, OnPointerMoved, handledEventsToo: true);
        AddHandler(PointerPressedEvent, OnPointerPressed, handledEventsToo: true);
        AddHandler(PointerReleasedEvent, OnPointerReleased, handledEventsToo: true);
        AddHandler(PointerWheelChangedEvent, OnWheel, handledEventsToo: true);
    }

    SecondaryStreamViewModel? Vm => DataContext as SecondaryStreamViewModel;

    public VideoHost VideoView => Video;

    protected override void OnDataContextChanged(EventArgs e)
    {
        base.OnDataContextChanged(e);
        if (Vm is not { } vm) return;
        Video.StreamId = vm.StreamId;
        Video.Session = vm.Parent.Session;
    }

    bool InVideo(PointerEventArgs e, out Point px)
    {
        var p = e.GetPosition(Video);
        var s = RenderScaling;
        px = new Point(p.X * s, p.Y * s);
        return p.X >= 0 && p.Y >= 0 && p.X < Video.Bounds.Width && p.Y < Video.Bounds.Height;
    }

    static uint? ButtonOf(PointerUpdateKind kind) => kind switch
    {
        PointerUpdateKind.LeftButtonPressed or PointerUpdateKind.LeftButtonReleased => 0,
        PointerUpdateKind.RightButtonPressed or PointerUpdateKind.RightButtonReleased => 1,
        PointerUpdateKind.MiddleButtonPressed or PointerUpdateKind.MiddleButtonReleased => 2,
        PointerUpdateKind.XButton1Pressed or PointerUpdateKind.XButton1Released => 3,
        PointerUpdateKind.XButton2Pressed or PointerUpdateKind.XButton2Released => 4,
        _ => null,
    };

    void OnPointerMoved(object? sender, PointerEventArgs e)
    {
        if (Vm is { } vm && InVideo(e, out var px))
            vm.Parent.PointerMoved(px.X, px.Y, vm.StreamId);
    }

    void OnPointerPressed(object? sender, PointerPressedEventArgs e)
    {
        if (Vm is not { } vm || !InVideo(e, out var px)) return;
        if (vm.Parent.OnVideoPressed()) return;
        if (ButtonOf(e.GetCurrentPoint(Video).Properties.PointerUpdateKind) is { } b)
        {
            vm.Parent.PointerMoved(px.X, px.Y, vm.StreamId);
            vm.Parent.PointerButton(b, true, vm.StreamId);
        }
    }

    void OnPointerReleased(object? sender, PointerReleasedEventArgs e)
    {
        if (Vm is { } vm && ButtonOf(e.GetCurrentPoint(Video).Properties.PointerUpdateKind) is { } b)
            vm.Parent.PointerButton(b, false, vm.StreamId);
    }

    void OnWheel(object? sender, PointerWheelEventArgs e)
    {
        if (Vm is { } vm && InVideo(e, out _)) vm.Parent.Wheel(e.Delta.X, e.Delta.Y);
    }
}
