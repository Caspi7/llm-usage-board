using System;
using System.Linq;
using System.Threading;
using System.Windows;
using Forms = System.Windows.Forms;

namespace LlmUsageBoard.App;

public partial class App : Application
{
    public static App Instance => (App)Current;
    private const string MutexName = "LlmUsageBoard_SingleInstance_Mutex";
    private Mutex? instanceMutex;
    private bool ownsMutex;
    private bool handingOff;
    private Forms.NotifyIcon? tray;
    private Forms.ContextMenuStrip? trayMenu;
    private Forms.ToolStripMenuItem? pinMenu;
    private MainWindow? boardWindow;
    private ConnectionsWindow? connections;
    private ThemeManager? themes;
    public BoardController Board { get; private set; } = null!;
    public bool IsQuitting { get; private set; }

    protected override async void OnStartup(StartupEventArgs e)
    {
        base.OnStartup(e);
        instanceMutex = new Mutex(true, MutexName, out ownsMutex);
        if (!ownsMutex) { Shutdown(); return; }
        themes = new ThemeManager();
        var store = new BoardStateStore();
        Board = new BoardController(store, new CoreBoardServices(store), themes);
        boardWindow = new MainWindow(Board);
        MainWindow = boardWindow;
        CreateTray();
        if (!e.Args.Contains("--tray")) boardWindow.Show();
        await Board.StartAsync();
    }
    private void CreateTray()
    {
        trayMenu = new Forms.ContextMenuStrip();
        trayMenu.Items.Add("Show/Hide Board", null, (_, _) => OnUi(ToggleBoard));
        trayMenu.Items.Add("Refresh Now", null, (_, _) => OnUi(async () => await Board.RefreshAsync()));
        trayMenu.Items.Add("Connections & Settings", null, (_, _) => OnUi(() => ShowConnections()));
        pinMenu = new Forms.ToolStripMenuItem("Pin to Desktop / Always on Top") { Checked = Board.Pinned };
        pinMenu.Click += (_, _) => OnUi(() => Board.Pinned = !Board.Pinned);
        trayMenu.Items.Add(pinMenu);
        trayMenu.Items.Add(new Forms.ToolStripSeparator());
        trayMenu.Items.Add("Quit", null, (_, _) => OnUi(Quit));
        trayMenu.Opening += (_, _) => { pinMenu.Checked = Board.Pinned; trayMenu.Items[1].Enabled = Board.CanRefresh; };
        tray = new Forms.NotifyIcon
        {
            Text = "LLM Usage Board v1.0.0",
            Icon = System.Drawing.SystemIcons.Application,
            ContextMenuStrip = trayMenu,
            Visible = true
        };
        tray.DoubleClick += (_, _) => OnUi(ShowBoard);
    }
    private void OnUi(Action action) => Dispatcher.BeginInvoke(action);
    public void ShowBoard()
    {
        if (boardWindow is null) return;
        boardWindow.Show(); boardWindow.WindowState = WindowState.Normal; boardWindow.Activate();
    }
    private void ToggleBoard()
    {
        if (boardWindow?.IsVisible == true) { boardWindow.SavePlacement(); boardWindow.Hide(); }
        else ShowBoard();
    }
    public void ShowConnections(bool updates = false)
    {
        ShowBoard();
        if (connections is not null)
        {
            if (updates) connections.ShowUpdates();
            connections.Activate(); return;
        }
        connections = new ConnectionsWindow(Board, updates) { Owner = boardWindow };
        connections.Closed += (_, _) => connections = null;
        connections.Show();
    }
    /// <summary>Invoke on UI thread only, after the updater verifies and prepares the installer.</summary>
    public void ReleaseInstanceForUpdate()
    {
        Dispatcher.VerifyAccess();
        if (handingOff) return;
        boardWindow?.SavePlacement();
        Board.Pause();
        if (tray is not null) tray.Visible = false;
        ReleaseMutex();
        handingOff = true;
    }
    public void RecoverUpdateHandoff()
    {
        Dispatcher.VerifyAccess();
        if (!handingOff) return;
        try { ownsMutex = instanceMutex?.WaitOne(0) == true; }
        catch (AbandonedMutexException) { ownsMutex = true; }
        if (!ownsMutex) { Quit(); return; }
        handingOff = false;
        if (tray is not null) tray.Visible = true;
        Board.Resume();
    }
    public void Quit()
    {
        if (IsQuitting) return;
        IsQuitting = true;
        boardWindow?.SavePlacement();
        Shutdown();
    }
    private void ReleaseMutex()
    {
        if (!ownsMutex) return;
        instanceMutex!.ReleaseMutex(); ownsMutex = false;
    }
    protected override void OnExit(ExitEventArgs e)
    {
        if (tray is not null) { tray.Visible = false; tray.Dispose(); }
        trayMenu?.Dispose();
        if (Board is not null) Board.Dispose();
        themes?.Dispose();
        ReleaseMutex(); instanceMutex?.Dispose();
        base.OnExit(e);
    }
}
