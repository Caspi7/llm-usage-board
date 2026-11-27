using System;
using System.Collections.Generic;
using System.Collections.ObjectModel;
using System.IO;
using System.Linq;
using System.Net.Http;
using System.Reflection;
using System.Threading;
using System.Threading.Tasks;
using LlmUsageBoard.Core.Models;
using LlmUsageBoard.Core.Providers;
using LlmUsageBoard.Core.Services;

namespace LlmUsageBoard.App;

public sealed class UpdateSourceUnavailableException : InvalidOperationException
{
    public UpdateSourceUnavailableException() : base("This build has no update repository configured.") { }
}

/// <summary>All Core-to-presentation mapping lives here, outside window code.</summary>
public sealed class CoreBoardServices : IBoardServices, IDisposable
{
    private readonly BoardStateStore store;
    private readonly HttpClient http = new() { Timeout = TimeSpan.FromSeconds(30) };
    private readonly IReadOnlyList<IUsageProvider> providers;
    private readonly GitHubUpdaterService? updater;
    private GitHubRelease? release;
    public CoreBoardServices(BoardStateStore store)
    {
        this.store = store;
        providers = UsagePollingService.CreateProviders(() => store.ToCore(), http);
        var repository = Assembly.GetExecutingAssembly().GetCustomAttributes<AssemblyMetadataAttribute>()
            .FirstOrDefault(a => a.Key == "UpdateRepository")?.Value;
        var parts = repository?.Split('/');
        if (parts is { Length: 2 } && parts.All(p => !string.IsNullOrWhiteSpace(p)))
            updater = new GitHubUpdaterService(parts[0], parts[1]);
    }
    public async Task<IReadOnlyList<ProviderCard>> RefreshAsync(IReadOnlyList<ProviderConnection> connections, CancellationToken cancellationToken)
    {
        // The controller owns scheduling; use PollAsync once so no second timer is started.
        var settings = store.ToCore(connections);
        await using var polling = new UsagePollingService(providers, store.Secrets, () => settings);
        IReadOnlyList<ProviderUsageSnapshot> snapshots = Array.Empty<ProviderUsageSnapshot>();
        polling.SnapshotsUpdated += (_, result) => snapshots = result;
        await polling.PollAsync(cancellationToken);
        return snapshots.Select(Map).ToArray();
    }
    public async Task<ConnectionResult> TestAsync(ProviderConnection connection, string apiKey, CancellationToken cancellationToken)
    {
        var id = BoardStateStore.CoreId(connection.Id);
        var snapshot = await providers.First(p => p.ProviderId == id).GetUsageAsync(
            new ProviderConnectionConfig { ProviderId = id, IsEnabled = true, HasSecret = !string.IsNullOrWhiteSpace(apiKey) },
            connection.IsLocal ? null : apiKey, cancellationToken);
        return new(snapshot.Status == ProviderStatus.Ok, snapshot.StatusMessage ?? snapshot.Status.ToString());
    }
    public async Task<UpdateRelease?> CheckForUpdatesAsync(CancellationToken cancellationToken)
    {
        if (updater is null) throw new UpdateSourceUnavailableException();
        release = await updater.CheckForUpdatesAsync("1.0.0", cancellationToken);
        return release is null ? null : new(release.Version, "The installer will be downloaded and verified before installation.");
    }
    public async Task InstallUpdateAsync(UpdateRelease selected, IProgress<double> progress, Action handoff, CancellationToken cancellationToken)
    {
        if (updater is null) throw new UpdateSourceUnavailableException();
        if (release is null || release.Version != selected.Version) throw new InvalidOperationException("Check for updates again.");
        var directory = Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), "LlmUsageBoard", "Updates");
        var installer = await updater.DownloadInstallerAsync(release, directory, new Progress<double>(v => progress.Report(v * 100)), cancellationToken);
        cancellationToken.ThrowIfCancellationRequested();
        handoff();
        using var process = updater.LaunchInstaller(installer);
    }
    public static ProviderCard Map(ProviderUsageSnapshot snapshot) => new()
    {
        Id = BoardStateStore.UiId(snapshot.ProviderId), Name = snapshot.DisplayName,
        Origin = snapshot.SourceKind, Plan = snapshot.PlanOrTier ?? "Plan unavailable", Status = snapshot.Status switch
        { ProviderStatus.Ok => "Online", ProviderStatus.AuthError => "Authentication error", ProviderStatus.RateLimited => "Rate limited", _ => snapshot.Status.ToString() },
        StatusResource = snapshot.Status switch
        { ProviderStatus.Ok => "OkBrush", ProviderStatus.AuthError or ProviderStatus.RateLimited => "ErrorBrush", _ => "WarningBrush" },
        Detail = snapshot.StatusMessage ?? "", LastUpdated = snapshot.LastUpdatedUtc,
        Quotas = new ObservableCollection<QuotaRow>(snapshot.Quotas.Select(q => new QuotaRow
        {
            Name = q.Label, Percent = q.UsedPercent, RateLimited = q.IsRateLimited, ResetsAt = q.ResetsAtUtc,
            Credits = q.RemainingDisplay is { Length: > 0 } remaining ? $"{remaining} remaining"
                : q.UsedDisplay is { Length: > 0 } used ? used + (q.LimitDisplay is { Length: > 0 } limit ? $" / {limit}" : " used") : ""
        }))
    };
    public void Dispose() => http.Dispose();
}
