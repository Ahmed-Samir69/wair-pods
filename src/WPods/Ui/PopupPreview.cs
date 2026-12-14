using System.Text.Json;
using WPods.Core;
using WPods.Nearby;

namespace WPods.Ui;

/// <summary>Hardware-free preview using exactly the production window, page and protocol.</summary>
internal sealed class PopupPreview : ApplicationContext
{
    internal static readonly NearbyOffer Demo = new(0, "AirPods Pro", Models.FromModelNumber("A2699")!,
        new PodBatteries(new Battery(85, BatteryStatus.Charging), new Battery(90, BatteryStatus.Charging),
            new Battery(65, BatteryStatus.Discharging), default), OfferState.Offer);

    private readonly MessageWriter _writer = new();
    private readonly ResolvedLocale _locale;
    private readonly PopupWindow _window;
    private readonly System.Windows.Forms.Timer _timer = new() { Interval = (int)CasePopupState.LifetimeMs };
    private readonly System.Windows.Forms.Timer _startupTimer = new() { Interval = 10_000 };
    private readonly bool _dark;
    private bool _shown;
    private bool _closed;

    public PopupPreview(Localization locales)
    {
        _locale = locales.Resolve("system");
        _dark = !WindowsTheme.AppsUseLight();
        Color background = _dark ? Color.FromArgb(0x2C, 0x2C, 0x30) : Color.FromArgb(0xFB, 0xFB, 0xFC);
        var pane = new WebPane(OnMessage, (_, _) => Fail("WebView2 process failed"));
        _window = new PopupWindow(background, _dark, pane);
        _window.CloseRequested += ExitThread;
        _window.ScaleChanged += () => Place(_height);
        _timer.Tick += (_, _) => ExitThread();
        _startupTimer.Tick += (_, _) => Fail("Popup page did not become ready within 10 seconds");
        // Queue until Application.Run has installed the context's exit handler. A synchronous startup failure
        // must not terminate the context before its message loop has even started.
        _ = _window.Handle;
        _window.BeginInvoke((Action)(() =>
        {
            _startupTimer.Start();
            _ = InitializeAsync(background);
        }));
    }

    private double _height = 400;

    private async Task InitializeAsync(Color background)
    {
        try
        {
            Place(_height);
            var environment = await WebPane.CreateEnvironmentAsync();
            if (_closed) return;
            await _window.Pane.InitializeAsync(environment, _window.Handle, "popup.html", background);
        }
        catch (Exception e)
        {
            Log.Error("preview", "popup preview failed", e);
            Fail(e.Message);
        }
    }

    private void OnMessage(WebPane pane, PageMessage message)
    {
        switch (message.Type)
        {
            case "ready":
                Utf8JsonWriter w = _writer.Begin("init");
                w.WriteBoolean("canOpenMain", false);
                MessageWriter.WriteLocale(w, _locale);
                w.WriteString("theme", _dark ? "dark" : "light");
                w.WriteBoolean("useAccent", false);
                w.WriteNull("accent");
                w.WriteBoolean("visible", true);
                w.WriteStartArray("offers");
                MessageWriter.WriteOffer(w, Demo, information: true, preview: true);
                w.WriteEndArray();
                pane.Post(_writer.End());
                break;
            case "popupSize" when message.Height > 0:
                Place(message.Height);
                if (!_shown)
                {
                    _startupTimer.Stop();
                    _shown = true;
                    _window.Show();
                    // Explicit user-launched preview can take focus; automatic production popups still never do.
                    NativeUi.SetForegroundWindow(_window.Handle);
                    _window.Pane.Focus();
                    pane.Post("{\"type\":\"focus\"}");
                    _timer.Start();
                }
                break;
            case "popupDismiss":
                ExitThread();
                break;
        }
    }

    private void Place(double height)
    {
        _height = height;
        (Rectangle area, uint dpi) = NativeUi.PrimaryMonitor();
        float scale = dpi / 96f;
        int width = (int)MathF.Round(PopupWindow.WidthDip * scale);
        int pixels = (int)Math.Ceiling(height * scale);
        int margin = (int)MathF.Round(PopupWindow.MarginDip * scale);
        _window.Bounds = new Rectangle(area.Right - margin - width, area.Bottom - margin - pixels, width, pixels);
        _window.Pane.SetBounds(new Rectangle(0, 0, width, pixels));
    }

    protected override void ExitThreadCore()
    {
        if (_closed) return;
        _closed = true;
        _startupTimer.Dispose();
        _timer.Dispose();
        _window.Destroy();
        base.ExitThreadCore();
    }

    private void Fail(string reason)
    {
        if (_closed) return;
        Log.Error("preview", reason);
        Environment.ExitCode = 1;
        ExitThread();
    }
}
