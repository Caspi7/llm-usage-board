using LlmUsageBoard.Core.Models;
using LlmUsageBoard.Core.Providers;
using LlmUsageBoard.Core.Security;

namespace LlmUsageBoard.Core.Services;

public sealed class UsagePollingService : IAsyncDisposable
{
    private readonly IReadOnlyList<IUsageProvider> _providers;
    private readonly ISecretStore _secrets;
    private readonly Func<AppSettings> _settings;
    private readonly Func<ProviderId, ProviderConnectionConfig>? _connections;
    private readonly object _gate = new();
    private long _requestId;
    private CancellationTokenSource? _lifetime;
    private Task? _loop;
    public UsagePollingService(IEnumerable<IUsageProvider> providers, ISecretStore secrets, Func<AppSettings> settings, Func<ProviderId, ProviderConnectionConfig>? connections = null)
        => (_providers, _secrets, _settings, _connections) = (providers.ToArray(), secrets, settings, connections);
    public UsagePollingService(ISecretStore secrets, Func<AppSettings> settings, HttpClient? httpClient = null)
        : this(CreateProviders(settings, httpClient), secrets, settings) { }
    public event EventHandler<IReadOnlyList<ProviderUsageSnapshot>>? SnapshotsUpdated;
    public static IReadOnlyList<IUsageProvider> CreateProviders(Func<AppSettings> settings, HttpClient? client = null) => new IUsageProvider[]
    {
        new OpenAiCodexProvider(() => settings().CustomCodexPath), new OpenAiApiProvider(client), new AnthropicClaudeProvider(client),
        new GoogleGeminiProvider(client), new OpenRouterProvider(client), new XaiGrokProvider(client), new DeepSeekProvider(client),
        new MistralProvider(client), new GroqProvider(client), new GitHubModelsProvider(client)
    };
    public Task PollAsync(CancellationToken cancellationToken = default)
    {
        long request;
        lock (_gate) request = ++_requestId;
        return Task.Run(async () =>
        {
            var settings = _settings();
            var enabled = settings.EnabledProviders.ToArray().Where(p => p.Value).Select(p => p.Key).ToHashSet();
            var tasks = new List<Task<ProviderUsageSnapshot>>();
            foreach (var provider in _providers.Where(p => enabled.Contains(p.ProviderId)))
            {
                cancellationToken.ThrowIfCancellationRequested();
                string? key = null;
                if (provider.ProviderId == ProviderId.OpenAiCodex)
                {
                    if (!Directory.Exists(OpenAiCodexProvider.ResolvePath(settings.CustomCodexPath))) continue;
                }
                else
                {
                    try { key = _secrets.Load(provider.ProviderId); }
                    catch (Exception ex) when (ex is IOException or UnauthorizedAccessException or System.Security.Cryptography.CryptographicException)
                    {
                        tasks.Add(Task.FromResult(new ProviderUsageSnapshot { ProviderId = provider.ProviderId, DisplayName = provider.DisplayName, Status = ProviderStatus.AuthError, StatusMessage = "Could not unlock the stored API key." }));
                        continue;
                    }
                    if (string.IsNullOrWhiteSpace(key)) continue;
                }
                var config = _connections?.Invoke(provider.ProviderId) ?? new() { ProviderId = provider.ProviderId, IsEnabled = true };
                if (!config.IsEnabled) continue;
                tasks.Add(FetchAsync(provider, config with { HasSecret = key is not null }, key, cancellationToken));
            }
            var snapshots = await Task.WhenAll(tasks).ConfigureAwait(false);
            cancellationToken.ThrowIfCancellationRequested();
            lock (_gate)
            {
                if (request != _requestId || cancellationToken.IsCancellationRequested) return;
                SnapshotsUpdated?.Invoke(this, snapshots);
            }
        }, cancellationToken);
    }
    private static async Task<ProviderUsageSnapshot> FetchAsync(IUsageProvider provider, ProviderConnectionConfig config, string? key, CancellationToken token)
    {
        try { return await provider.GetUsageAsync(config, key, token).ConfigureAwait(false); }
        catch (OperationCanceledException) when (token.IsCancellationRequested) { throw; }
        catch (Exception ex) when (ex is HttpRequestException or IOException or System.Security.Cryptography.CryptographicException or UnauthorizedAccessException or OperationCanceledException)
        {
            return new() { ProviderId = provider.ProviderId, DisplayName = provider.DisplayName, SourceKind = provider.ProviderId == ProviderId.OpenAiCodex ? "Local" : "API", Status = ProviderStatus.Offline, StatusMessage = "Could not retrieve provider usage." };
        }
    }
    public void Start(CancellationToken cancellationToken = default)
    {
        lock (_gate)
        {
            if (_loop is { IsCompleted: false }) return;
            _lifetime?.Dispose();
            _lifetime = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken);
            var token = _lifetime.Token;
            _loop = Task.Run(async () =>
            {
                while (!token.IsCancellationRequested)
                {
                    await PollAsync(token).ConfigureAwait(false);
                    await Task.Delay(TimeSpan.FromSeconds(Math.Max(1, _settings().RefreshIntervalSeconds)), token).ConfigureAwait(false);
                }
            }, token);
        }
    }
    public async Task StopAsync()
    {
        Task? loop;
        lock (_gate) { ++_requestId; _lifetime?.Cancel(); loop = _loop; }
        if (loop is not null) try { await loop.ConfigureAwait(false); } catch (OperationCanceledException) { }
    }
    public async ValueTask DisposeAsync() { await StopAsync().ConfigureAwait(false); _lifetime?.Dispose(); }
}
