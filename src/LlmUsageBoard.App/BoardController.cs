using System;
using System.Collections.ObjectModel;
using System.Linq;
using System.Threading;
using System.Threading.Tasks;
using System.Windows.Threading;

namespace LlmUsageBoard.App;

public sealed class BoardController : ObservableModel, IDisposable
{
    public BoardSettings Settings { get; }
    public BoardStateStore Store { get; }
    public ThemeManager Themes { get; }
    public IBoardServices Services { get; }
    public ObservableCollection<ProviderCard> Providers { get; } = new();
    private readonly CancellationTokenSource lifetime = new();
    private readonly DispatcherTimer clock = new() { Interval = TimeSpan.FromSeconds(1) };
    private DateTimeOffset nextRefresh = DateTimeOffset.MinValue;
    private bool refreshBusy;
    public bool RefreshBusy { get => refreshBusy; private set { if (Set(ref refreshBusy, value)) { Changed(nameof(CanRefresh)); Changed(nameof(RefreshLabel)); } } }
    public bool CanRefresh => !RefreshBusy;
    public string RefreshLabel => RefreshBusy ? "Refreshing…" : "Refresh now";
    public bool IsEmpty => Providers.Count == 0;
    public string ProviderSummary => $"{Providers.Count} connected {(Providers.Count == 1 ? "provider" : "providers")}";
    private string message = "";
    public string Message { get => message; set => Set(ref message, value); }
    private bool updateBusy;
    public bool UpdateBusy { get => updateBusy; private set { if (Set(ref updateBusy, value)) Changed(nameof(CanUpdate)); } }
    public bool CanUpdate => !UpdateBusy;
    private string updateMessage = "Check for a newer release.";
    public string UpdateMessage { get => updateMessage; private set => Set(ref updateMessage, value); }
    private double updateProgress;
    public double UpdateProgress { get => updateProgress; private set => Set(ref updateProgress, value); }
    public UpdateRelease? Release { get; private set; }
    public bool HasUpdate => Release is not null;
    public string UpdateLabel => Release is null ? "Check for updates" : $"1-click update to {Release.Version}";
    public string UpdatePill => Release is null ? "" : $"Update {Release.Version}";
    public bool Compact { get => Settings.Compact; set { Settings.Compact = value; Changed(); Changed(nameof(CompactLabel)); Save(); } }
    public string CompactLabel => Compact ? "Expand" : "Compact";
    public bool Pinned { get => Settings.Topmost; set { Settings.Topmost = value; Changed(); Changed(nameof(PinLabel)); Save(); } }
    public string PinLabel => Pinned ? "Unpin" : "Pin";
    public string ThemeLabel => $"Theme: {(Settings.Theme == BoardTheme.DarkBlue ? "Dark Blue" : Settings.Theme)}";

    public BoardController(BoardStateStore store, IBoardServices services, ThemeManager themes)
    {
        Store = store; Settings = store.Load(); Services = services; Themes = themes;
        Message = store.LoadWarning ?? "";
        Themes.Changed += OnThemeChanged;
        Themes.Apply(Settings.Theme);
        clock.Tick += Tick;
    }
    public async Task StartAsync()
    {
        clock.Start();
        await RefreshAsync();
        if (Settings.AutoCheckUpdates) await CheckOrInstallUpdateAsync(false);
    }
    public void Pause() => clock.Stop();
    public void Resume() { clock.Start(); nextRefresh = DateTimeOffset.MinValue; }
    private async void Tick(object? sender, EventArgs e)
    {
        foreach (var provider in Providers) foreach (var quota in provider.Quotas) quota.Tick();
        if (DateTimeOffset.UtcNow >= nextRefresh) await RefreshAsync();
    }
    public async Task RefreshAsync()
    {
        if (RefreshBusy || lifetime.IsCancellationRequested) return;
        RefreshBusy = true;
        nextRefresh = DateTimeOffset.UtcNow.AddSeconds(Settings.RefreshSeconds);
        try
        {
            var connected = Settings.Connections.Where(c => c.Enabled && c.Configured).ToArray();
            var snapshots = await Services.RefreshAsync(connected, lifetime.Token);
            Providers.Clear();
            foreach (var snapshot in snapshots.Where(s => Settings.Connections.Any(c => c.Enabled && c.Configured && c.Id == s.Id))) Providers.Add(snapshot);
            Changed(nameof(IsEmpty)); Changed(nameof(ProviderSummary));
            Message = connected.Length == 0 && Settings.Connections.Any(c => c.Enabled)
                ? "Enabled providers need an API key or a detected Codex folder. Open Connections to finish setup." : Store.LoadWarning ?? "";
        }
        catch (OperationCanceledException) { }
        catch (Exception) { Message = "Usage refresh failed. Check your connections and try again."; }
        finally { RefreshBusy = false; }
    }
    public void ApplyTheme(BoardTheme theme) { Settings.Theme = theme; Themes.Apply(theme); Changed(nameof(ThemeLabel)); Save(); }
    public void CycleTheme() => ApplyTheme((BoardTheme)(((int)Settings.Theme + 1) % 4));
    private void OnThemeChanged()
    {
        foreach (var connection in Settings.Connections) connection.ThemeChanged();
        var items = Providers.ToArray(); Providers.Clear();
        foreach (var item in items) { foreach (var quota in item.Quotas) quota.ThemeChanged(); Providers.Add(item); }
    }
    public bool Save()
    {
        try { Store.Save(Settings); return true; }
        catch (Exception ex) when (ex is System.IO.IOException or UnauthorizedAccessException)
        { Message = "Settings could not be saved. Check access to the app's local data folder."; return false; }
    }
    public async Task CheckOrInstallUpdateAsync(bool installIfAvailable = true)
    {
        if (UpdateBusy) return;
        UpdateBusy = true; UpdateProgress = 0;
        try
        {
            if (Release is null || !installIfAvailable)
            {
                UpdateMessage = "Checking for updates…";
                Release = await Services.CheckForUpdatesAsync(lifetime.Token);
                UpdateMessage = Release is null ? "You're up to date." : $"{Release.Version} is ready. {Release.Notes}";
                Changed(nameof(HasUpdate)); Changed(nameof(UpdateLabel)); Changed(nameof(UpdatePill));
            }
            else
            {
                UpdateMessage = "Preparing update…";
                await Services.InstallUpdateAsync(Release, new Progress<double>(v => UpdateProgress = Math.Clamp(v, 0, 100)),
                    () => App.Instance.Dispatcher.Invoke(App.Instance.ReleaseInstanceForUpdate), lifetime.Token);
                App.Instance.Quit();
            }
        }
        catch (OperationCanceledException) { UpdateMessage = "Update canceled."; App.Instance.RecoverUpdateHandoff(); }
        catch (Exception ex)
        {
            UpdateMessage = ex is UpdateSourceUnavailableException ? ex.Message : "Update failed. Check your connection and try again.";
            App.Instance.RecoverUpdateHandoff();
        }
        finally { UpdateBusy = false; }
    }
    public void Dispose()
    {
        clock.Stop(); clock.Tick -= Tick; Themes.Changed -= OnThemeChanged;
        lifetime.Cancel(); lifetime.Dispose();
        if (Services is IDisposable disposable) disposable.Dispose();
    }
}
