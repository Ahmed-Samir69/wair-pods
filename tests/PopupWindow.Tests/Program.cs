using System.Runtime.InteropServices;
using System.Text.Json;
using WPods.Ui;

internal static partial class Program
{
    [STAThread]
    private static void Main(string[] args)
    {
        Application.SetHighDpiMode(HighDpiMode.PerMonitorV2);
        Application.EnableVisualStyles();
        Application.SetCompatibleTextRenderingDefault(false);
        using var context = new ApplicationContext();
        var popupPane = new WebPane((_, _) => { }, (_, _) => { });
        var mainPane = new WebPane((_, _) => { }, (_, _) => { });
        var popup = new PopupWindow(Color.White, false, popupPane);
        var main = new MainWindow(new Rectangle(100, 100, 400, 640), Color.White, false,
            "WPods window regression test", SystemIcons.Application, mainPane);
        using var timer = new System.Windows.Forms.Timer { Interval = 100 };
        timer.Tick += (_, _) =>
        {
            timer.Stop();
            popup.Show();
            main.ShowAndActivate();
            bool visible = IsWindowVisible(main.Handle);
            NativeUi.ShowWindow(main.Handle, 0);
            main.ShowAndActivate();
            bool visibleAgain = IsWindowVisible(main.Handle);
            main.WindowState = FormWindowState.Minimized;
            main.ShowAndActivate();
            bool restored = IsWindowVisible(main.Handle) && main.WindowState == FormWindowState.Normal;
            File.WriteAllText(args[0], JsonSerializer.Serialize(new { MainVisible = visible, VisibleAgain = visibleAgain, Restored = restored }));
            Environment.ExitCode = visible && visibleAgain && restored ? 0 : 1;
            main.Destroy();
            popup.Destroy();
            context.ExitThread();
        };
        timer.Start();
        Application.Run(context);
    }

    [LibraryImport("user32.dll")]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static partial bool IsWindowVisible(nint hwnd);
}
