using System;
using System.Collections.Generic;
using System.Collections.ObjectModel;
using System.ComponentModel;
using System.Runtime.CompilerServices;
using System.Threading;
using System.Threading.Tasks;
using System.Windows;
using System.Windows.Media;

namespace LlmUsageBoard.App;

public abstract class ObservableModel : INotifyPropertyChanged
{
    public event PropertyChangedEventHandler? PropertyChanged;
    protected void Changed([CallerMemberName] string? name = null) => PropertyChanged?.Invoke(this, new(name));
    protected bool Set<T>(ref T field, T value, [CallerMemberName] string? name = null)
    {
        if (EqualityComparer<T>.Default.Equals(field, value)) return false;
        field = value; Changed(name); return true;
    }
}

public enum BoardTheme { System, Light, Dark, DarkBlue }

public sealed class ProviderConnection : ObservableModel
{
    public string Id { get; set; } = "";
    public string Name { get; set; } = "";
    public bool IsLocal { get; set; }
    private bool enabled;
    public bool Enabled { get => enabled; set => Set(ref enabled, value); }
    public bool HasSavedKey { get; set; }
    public string CustomPath { get; set; } = "";
    private string status = "Not tested";
    public string Status { get => status; set { Set(ref status, value); Changed(nameof(StatusBrush)); } }
    private bool? testSuccess;
    public Brush StatusBrush => (Brush)Application.Current.FindResource(testSuccess == true ? "OkTextBrush" : testSuccess == false ? "ErrorTextBrush" : "WarningTextBrush");
    public Brush OriginBrush => (Brush)Application.Current.FindResource(IsLocal ? "LocalTextBrush" : "ApiTextBrush");
    public void SetTestResult(bool success, string message) { testSuccess = success; Status = message; }
    public void PathChanged() => Changed(nameof(CustomPath));
    private bool busy;
    public bool Busy { get => busy; set { if (Set(ref busy, value)) Changed(nameof(CanTest)); } }
    public bool CanTest => !Busy;
    public string KeyHint => IsLocal ? "Uses the local Codex sign-in session" : !HasSavedKey ? "No saved key" : "Key saved securely";
    public string Origin => IsLocal ? "Local" : "API";
    public string EffectivePath
    {
        get
        {
            try { return LlmUsageBoard.Core.Providers.OpenAiCodexProvider.ResolvePath(Environment.ExpandEnvironmentVariables(CustomPath.Trim())); }
            catch (Exception ex) when (ex is ArgumentException or NotSupportedException or System.IO.IOException) { return ""; }
        }
    }
    public bool Configured => IsLocal ? System.IO.Directory.Exists(EffectivePath) : HasSavedKey;
    public void KeyChanged() { Changed(nameof(KeyHint)); }
    public void ThemeChanged() { Changed(nameof(StatusBrush)); Changed(nameof(OriginBrush)); }
}

public sealed class BoardSettings
{
    public BoardTheme Theme { get; set; } = BoardTheme.System;
    public int RefreshSeconds { get; set; } = 60;
    public bool AutoCheckUpdates { get; set; } = true;
    public bool Topmost { get; set; }
    public bool Compact { get; set; }
    public double Left { get; set; } = 100;
    public double Top { get; set; } = 100;
    public double Width { get; set; } = 560;
    public double Height { get; set; } = 640;
    public List<ProviderConnection> Connections { get; set; } = new();
}

public sealed class QuotaRow : ObservableModel
{
    public string Name { get; init; } = "";
    public double? Percent { get; init; }
    public bool RateLimited { get; init; }
    public string Credits { get; init; } = "";
    public DateTimeOffset? ResetsAt { get; init; }
    public double BarValue => Percent is { } p && double.IsFinite(p) ? Math.Clamp(p, 0, 100) : 0;
    public string Amount => Percent is { } percent && double.IsFinite(percent) ? $"{percent:0.#}%{(Credits.Length > 0 ? " · " + Credits : "")}" : Credits.Length > 0 ? Credits : "Usage unavailable";
    public Brush UsageBrush => (Brush)Application.Current.FindResource(RateLimited || Percent >= 95 ? "ErrorBrush" : Percent >= 75 ? "WarningBrush" : "OkBrush");
    public string Countdown
    {
        get
        {
            if (ResetsAt is not { } reset) return "Reset time unavailable";
            var time = reset - DateTimeOffset.UtcNow;
            return time <= TimeSpan.Zero ? "Reset due" : $"Resets in {(int)time.TotalHours}h {time.Minutes}m";
        }
    }
    public void Tick() => Changed(nameof(Countdown));
    public void ThemeChanged() => Changed(nameof(UsageBrush));
}

public sealed class ProviderCard
{
    public string Id { get; init; } = "";
    public string Name { get; init; } = "";
    public string Origin { get; init; } = "API";
    public string Plan { get; init; } = "Plan unavailable";
    public string Status { get; init; } = "Offline";
    // Map Core online/OK => OkBrush, warning/offline => WarningBrush,
    // rate limited/auth error => ErrorBrush. Status text conveys meaning without color.
    public string StatusResource { get; init; } = "WarningBrush";
    public Brush StatusBrush => (Brush)Application.Current.FindResource(StatusResource.Replace("Brush", "TextBrush"));
    public Brush OriginBrush => (Brush)Application.Current.FindResource(Origin == "Local" ? "LocalTextBrush" : "ApiTextBrush");
    public DateTimeOffset? LastUpdated { get; init; }
    public string Updated => LastUpdated is { } date ? $"Updated {date.ToLocalTime():HH:mm:ss}" : "No usage received yet";
    public string Detail { get; init; } = "";
    public ObservableCollection<QuotaRow> Quotas { get; init; } = new();
}

public sealed record UpdateRelease(string Version, string Notes);
public sealed record ConnectionResult(bool Success, string Message);

/// <summary>UI-owned mapping boundary. Implement with the completed Core services.</summary>
public interface IBoardServices
{
    Task<IReadOnlyList<ProviderCard>> RefreshAsync(IReadOnlyList<ProviderConnection> connections, CancellationToken cancellationToken);
    Task<ConnectionResult> TestAsync(ProviderConnection connection, string apiKey, CancellationToken cancellationToken);
    Task<UpdateRelease?> CheckForUpdatesAsync(CancellationToken cancellationToken);
    Task InstallUpdateAsync(UpdateRelease release, IProgress<double> progress, Action releaseInstanceForHandoff, CancellationToken cancellationToken);
}


