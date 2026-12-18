using Avalonia;
using Avalonia.Controls;
using Avalonia.Media;

namespace NexaDesk.Views;

/// <summary>
/// Renders a 24x24 Lucide icon geometry preserving its native viewBox padding and uniform
/// stroke weight, rather than stretching each glyph's tight bounding box to fill Width x Height.
/// </summary>
public sealed class LucideIcon : Control
{
    public static readonly StyledProperty<Geometry?> DataProperty =
        AvaloniaProperty.Register<LucideIcon, Geometry?>(nameof(Data));

    public static readonly StyledProperty<IBrush?> StrokeProperty =
        AvaloniaProperty.Register<LucideIcon, IBrush?>(nameof(Stroke));

    public static readonly StyledProperty<double> StrokeThicknessProperty =
        AvaloniaProperty.Register<LucideIcon, double>(nameof(StrokeThickness), 1.9);

    static LucideIcon()
    {
        AffectsRender<LucideIcon>(DataProperty, StrokeProperty, StrokeThicknessProperty);
    }

    public Geometry? Data
    {
        get => GetValue(DataProperty);
        set => SetValue(DataProperty, value);
    }

    public IBrush? Stroke
    {
        get => GetValue(StrokeProperty);
        set => SetValue(StrokeProperty, value);
    }

    public double StrokeThickness
    {
        get => GetValue(StrokeThicknessProperty);
        set => SetValue(StrokeThicknessProperty, value);
    }

    public override void Render(DrawingContext context)
    {
        if (Data is not { } geometry || Stroke is not { } stroke) return;
        var w = Bounds.Width;
        var h = Bounds.Height;
        if (w <= 0 || h <= 0) return;
        var scale = Math.Min(w, h) / 24.0;
        var ox = (w - 24.0 * scale) / 2.0;
        var oy = (h - 24.0 * scale) / 2.0;
        var pen = new Pen(stroke, StrokeThickness, lineCap: PenLineCap.Round, lineJoin: PenLineJoin.Round);
        using (context.PushTransform(Matrix.CreateScale(scale, scale) * Matrix.CreateTranslation(ox, oy)))
        {
            context.DrawGeometry(null, pen, geometry);
        }
    }
}
