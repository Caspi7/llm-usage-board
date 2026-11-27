using System.Net;
using System.Security.Cryptography;
using System.Text;
using LlmUsageBoard.Core.Models;
using LlmUsageBoard.Core.Providers;
using LlmUsageBoard.Core.Security;
using LlmUsageBoard.Core.Services;

namespace LlmUsageBoard.Tests;

public sealed class CoreTests : IDisposable
{
    private readonly string _directory = Path.Combine(Path.GetTempPath(), "LlmUsageBoardTests", Guid.NewGuid().ToString("N"));
    public CoreTests() => Directory.CreateDirectory(_directory);
    public void Dispose() => Directory.Delete(_directory, true);
    private const string Event = """
        {"timestamp":"2026-11-27T12:00:00Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"total_tokens":12345}},"rate_limits":{"primary":{"window_minutes":300,"used_percent":25,"resets_at":1800000000},"secondary":{"window_minutes":10080,"used_percent":100,"resets_at":1800000100},"credits":{"balance":"12.50","has_credits":true,"unlimited":false},"plan_type":"plus"}}}
        """;

    [Fact]
    public void CodexParsesWindowsCreditsPlanAndTokens()
    {
        var result = Assert.IsType<ProviderUsageSnapshot>(OpenAiCodexProvider.ParseTokenCount(Event));
        Assert.Equal("Local", result.SourceKind);
        Assert.Equal("plus", result.PlanOrTier);
        Assert.Equal(ProviderStatus.RateLimited, result.Status);
        Assert.Equal("5h Limit", result.Quotas[0].Label);
        Assert.Equal(25, result.Quotas[0].UsedPercent);
        Assert.Equal(DateTimeOffset.FromUnixTimeSeconds(1800000000), result.Quotas[0].ResetsAtUtc);
        Assert.Equal("Weekly Limit", result.Quotas[1].Label);
        Assert.Equal("12.50", result.Quotas[2].RemainingDisplay);
        Assert.Equal("12345", result.Quotas[3].UsedDisplay);
        Assert.Null(OpenAiCodexProvider.ParseTokenCount("{truncated"));
        Assert.Null(OpenAiCodexProvider.ParseTokenCount("{\"type\":\"other\"}"));
    }
    [Fact]
    public async Task CodexSelectsNewestEventAcrossSessionsAndIgnoresPartialWrites()
    {
        var sessions = Path.Combine(_directory, "sessions", "nested"); Directory.CreateDirectory(sessions);
        await File.WriteAllTextAsync(Path.Combine(_directory, "config.toml"), "model = \"gpt-test\"\n[profiles.other]\nmodel = \"wrong\"");
        await File.WriteAllTextAsync(Path.Combine(sessions, "one.jsonl"), Event + "\n{truncated");
        await File.WriteAllTextAsync(Path.Combine(sessions, "two.jsonl"), Event.Replace("2026-11-27", "2026-11-26"));
        var provider = new OpenAiCodexProvider(() => _directory);
        var snapshot = await provider.GetUsageAsync(new(), null);
        Assert.Equal(DateTimeOffset.Parse("2026-11-27T12:00:00Z"), snapshot.LastUpdatedUtc);
        Assert.Contains("gpt-test", snapshot.StatusMessage);
    }
    [Fact]
    public void BalanceParsersPreserveAmounts()
    {
        var router = Assert.Single(OpenRouterProvider.ParseCredits("""{"data":{"total_credits":20,"total_usage":5}}"""));
        Assert.Equal(25, router.UsedPercent); Assert.Equal("15", router.RemainingDisplay);
        var deepSeek = Assert.Single(DeepSeekProvider.ParseBalance("""{"balance_infos":[{"total_balance":"12.34","currency":"USD"}]}"""));
        Assert.Equal("12.34", deepSeek.RemainingDisplay); Assert.Equal("Balance (USD)", deepSeek.Label);
    }
    [DpapiFact]
    public void DpapiEncryptsRoundTripsAndDeletesIndividualKeys()
    {
        if (!OperatingSystem.IsWindows()) return;
        var path = Path.Combine(_directory, "secrets.dat"); var store = new DpapiSecretStore(path);
        store.Store(ProviderId.OpenAiApi, "secret-test-value"); store.Store(ProviderId.Groq, "other-key");
        Assert.DoesNotContain("secret-test-value", Encoding.UTF8.GetString(File.ReadAllBytes(path)));
        Assert.Equal("secret-test-value", new DpapiSecretStore(path).Load(ProviderId.OpenAiApi));
        store.Delete(ProviderId.OpenAiApi); Assert.False(store.HasSecret(ProviderId.OpenAiApi)); Assert.Equal("other-key", store.Load(ProviderId.Groq));
    }
    [Fact]
    public async Task SettingsRoundTripAndRecoverFromMalformedJson()
    {
        var path = Path.Combine(_directory, "settings.json"); var service = new SettingsService(path);
        Assert.True((await service.LoadAsync()).AlwaysOnTop);
        await service.SaveAsync(new() { Theme = AppTheme.DarkBlue, EnabledProviders = new() { [ProviderId.Groq] = true } });
        Assert.Equal(AppTheme.DarkBlue, (await service.LoadAsync()).Theme);
        Assert.True((await service.LoadAsync()).EnabledProviders[ProviderId.Groq]);
        await File.WriteAllTextAsync(path, "{bad"); Assert.Equal(60, (await service.LoadAsync()).RefreshIntervalSeconds);
    }
    [Theory]
    [InlineData(401, ProviderStatus.AuthError)]
    [InlineData(403, ProviderStatus.AuthError)]
    [InlineData(429, ProviderStatus.RateLimited)]
    [InlineData(500, ProviderStatus.Offline)]
    [InlineData(200, ProviderStatus.Ok)]
    public async Task HttpStatusesAreReportedWithoutExposingResponseSecrets(int status, ProviderStatus expected)
    {
        using var client = new HttpClient(new Handler(request =>
        {
            Assert.Equal("Bearer", request.Headers.Authorization?.Scheme);
            return new((HttpStatusCode)status) { Content = new StringContent("secret-response") };
        }));
        var result = await new OpenAiApiProvider(client).GetUsageAsync(new(), "key");
        Assert.Equal(expected, result.Status); Assert.DoesNotContain("secret", result.StatusMessage!);
    }
    [Fact]
    public void RateHeadersSupportBothProviderConventions()
    {
        using var response = new HttpResponseMessage(HttpStatusCode.OK);
        response.Headers.Add("x-ratelimit-limit-requests", "100"); response.Headers.Add("x-ratelimit-remaining-requests", "25"); response.Headers.Add("x-ratelimit-reset-requests", "1m30s");
        response.Headers.Add("anthropic-ratelimit-tokens-limit", "1000"); response.Headers.Add("anthropic-ratelimit-tokens-remaining", "0");
        var quotas = HttpUsageProvider.ParseRateLimitHeaders(response);
        Assert.Equal(75, quotas.Single(q => q.Label == "requests").UsedPercent);
        Assert.NotNull(quotas.Single(q => q.Label == "requests").ResetsAtUtc);
        Assert.True(quotas.Single(q => q.Label == "tokens").IsRateLimited);
    }
    [Fact]
    public async Task PollingReevaluatesEnabledProvidersAndActualSecrets()
    {
        var settings = new AppSettings { CustomCodexPath = _directory, EnabledProviders = new() { [ProviderId.OpenAiCodex] = true, [ProviderId.Groq] = true, [ProviderId.OpenAiApi] = false } };
        var local = new FakeProvider(ProviderId.OpenAiCodex); var groq = new FakeProvider(ProviderId.Groq); var api = new FakeProvider(ProviderId.OpenAiApi);
        var secrets = new MemorySecrets(); secrets.Store(ProviderId.OpenAiApi, "key");
        await using var polling = new UsagePollingService(new[] { local, groq, api }, secrets, () => settings);
        IReadOnlyList<ProviderUsageSnapshot>? published = null; polling.SnapshotsUpdated += (_, snapshots) => published = snapshots;
        await polling.PollAsync(); Assert.Single(published!); Assert.Equal(1, local.Calls); Assert.Equal(0, groq.Calls); Assert.Equal(0, api.Calls);
        settings.EnabledProviders[ProviderId.OpenAiCodex] = false; settings.EnabledProviders[ProviderId.OpenAiApi] = true;
        await polling.PollAsync(); Assert.Equal(1, local.Calls); Assert.Equal(1, api.Calls);
        settings.EnabledProviders.Clear(); await polling.PollAsync(); Assert.Empty(published!);
    }
    [Fact]
    public async Task PollingDoesNotPublishSupersededRequests()
    {
        var settings = new AppSettings { EnabledProviders = new() { [ProviderId.Groq] = true } };
        var first = new TaskCompletionSource<ProviderUsageSnapshot>(TaskCreationOptions.RunContinuationsAsynchronously);
        var entered = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        var provider = new FakeProvider(ProviderId.Groq) { Fetch = call => { if (call != 1) return Task.FromResult(new ProviderUsageSnapshot()); entered.SetResult(); return first.Task; } };
        var secrets = new MemorySecrets(); secrets.Store(ProviderId.Groq, "key");
        await using var polling = new UsagePollingService(new[] { provider }, secrets, () => settings);
        var publications = 0; polling.SnapshotsUpdated += (_, _) => publications++;
        var old = polling.PollAsync(); await entered.Task.WaitAsync(TimeSpan.FromSeconds(5));
        await polling.PollAsync(); first.SetResult(new()); await old; Assert.Equal(1, publications);
    }
    [Theory]
    [InlineData("v1.2.3", "1.2.3+build", 0)]
    [InlineData("1.10.0", "1.9.9", 1)]
    [InlineData("1.0.0", "1.0.0-rc.1", 1)]
    [InlineData("1.0.0-alpha.2", "1.0.0-alpha.10", -1)]
    [InlineData("1.0.0-alpha", "1.0.0-beta", -1)]
    [InlineData("1.0.0-1", "1.0.0-alpha", -1)]
    public void SemVerUsesSemanticPrecedence(string left, string right, int sign) => Assert.Equal(sign, Math.Sign(GitHubUpdaterService.CompareSemVer(left, right)));
    [Theory]
    [InlineData("1.2")]
    [InlineData("1.2.3-01")]
    [InlineData("01.2.3")]
    public void InvalidSemVerIsRejected(string version) => Assert.Throws<FormatException>(() => GitHubUpdaterService.CompareSemVer(version, "1.0.0"));
    [Fact]
    public async Task UpdaterVerifiesDownloadedBytesAndRejectsTampering()
    {
        var bytes = Encoding.UTF8.GetBytes("installer fixture");
        using var client = new HttpClient(new Handler(_ => new(HttpStatusCode.OK) { Content = new ByteArrayContent(bytes) }));
        var updater = new GitHubUpdaterService("owner", "repo", client);
        var release = new GitHubRelease("1.2.3", "setup.exe", new("https://example.test/setup.exe"), Convert.ToHexString(SHA256.HashData(bytes)));
        var path = await updater.DownloadInstallerAsync(release, _directory);
        Assert.Equal(bytes, await File.ReadAllBytesAsync(path));
        await File.WriteAllTextAsync(path, "tampered"); Assert.Throws<InvalidDataException>(() => updater.LaunchInstaller(path));
        await Assert.ThrowsAsync<InvalidDataException>(() => updater.DownloadInstallerAsync(release with { Sha256 = new string('0', 64), InstallerName = "bad.exe" }, _directory));
        Assert.False(File.Exists(Path.Combine(_directory, "bad.exe"))); Assert.Empty(Directory.GetFiles(_directory, "*.tmp"));
    }
    [Fact]
    public async Task ReleaseCheckSelectsInstallerAndVerifiesSemVer()
    {
        using var client = new HttpClient(new Handler(request =>
        {
            Assert.Equal("https://api.github.com/repos/owner/repo/releases/latest", request.RequestUri!.AbsoluteUri);
            Assert.NotEmpty(request.Headers.UserAgent);
            return new(HttpStatusCode.OK) { Content = new StringContent("""
                {"tag_name":"v1.10.0","draft":false,"prerelease":false,"assets":[{"name":"setup.exe","browser_download_url":"https://example.test/setup.exe","digest":"sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}]}
                """) };
        }));
        var updater = new GitHubUpdaterService("owner", "repo", client);
        Assert.Equal("setup.exe", (await updater.CheckForUpdatesAsync("1.9.0"))!.InstallerName);
        Assert.Null(await updater.CheckForUpdatesAsync("1.10.0"));
    }
    [Fact]
    public async Task ProviderSpecificAuthenticationUsesHeaders()
    {
        var seen = new List<Uri>();
        using var client = new HttpClient(new Handler(request =>
        {
            seen.Add(request.RequestUri!);
            if (request.RequestUri!.Host == "api.anthropic.com")
            {
                Assert.Equal("key", Assert.Single(request.Headers.GetValues("x-api-key")));
                Assert.Equal("2023-06-01", Assert.Single(request.Headers.GetValues("anthropic-version")));
            }
            else Assert.Equal("key", Assert.Single(request.Headers.GetValues("x-goog-api-key")));
            Assert.Null(request.Headers.Authorization);
            Assert.DoesNotContain("key", request.RequestUri.Query);
            return new(HttpStatusCode.OK) { Content = new StringContent("{}") };
        }));
        Assert.Equal(ProviderStatus.Ok, (await new AnthropicClaudeProvider(client).GetUsageAsync(new(), "key")).Status);
        Assert.Equal(ProviderStatus.Ok, (await new GoogleGeminiProvider(client).GetUsageAsync(new(), "key")).Status);
        Assert.Equal(2, seen.Count);
    }
    [Fact]
    public async Task CancelledPollDoesNotPublish()
    {
        var secrets = new MemorySecrets(); secrets.Store(ProviderId.Groq, "key");
        await using var polling = new UsagePollingService(new[] { new FakeProvider(ProviderId.Groq) }, secrets,
            () => new AppSettings { EnabledProviders = new() { [ProviderId.Groq] = true } });
        polling.SnapshotsUpdated += (_, _) => Assert.Fail("Cancelled requests must not publish.");
        using var cancellation = new CancellationTokenSource(); cancellation.Cancel();
        await Assert.ThrowsAnyAsync<OperationCanceledException>(() => polling.PollAsync(cancellation.Token));
    }
    private sealed class Handler(Func<HttpRequestMessage, HttpResponseMessage> respond) : HttpMessageHandler
    {
        protected override Task<HttpResponseMessage> SendAsync(HttpRequestMessage request, CancellationToken cancellationToken) => Task.FromResult(respond(request));
    }
    private sealed class FakeProvider(ProviderId id) : IUsageProvider
    {
        public ProviderId ProviderId => id;
        public string DisplayName => id.ToString();
        public int Calls { get; private set; }
        public Func<int, Task<ProviderUsageSnapshot>>? Fetch { get; init; }
        public Task<ProviderUsageSnapshot> GetUsageAsync(ProviderConnectionConfig config, string? apiKey, CancellationToken cancellationToken = default)
        { Calls++; return Fetch?.Invoke(Calls) ?? Task.FromResult(new ProviderUsageSnapshot { ProviderId = id }); }
    }
    private sealed class MemorySecrets : ISecretStore
    {
        private readonly Dictionary<ProviderId, string> _keys = new();
        public string? Load(ProviderId providerId) => _keys.GetValueOrDefault(providerId);
        public bool HasSecret(ProviderId providerId) => _keys.ContainsKey(providerId);
        public void Store(ProviderId providerId, string secret) => _keys[providerId] = secret;
        public void Delete(ProviderId providerId) => _keys.Remove(providerId);
    }
}

public sealed class DpapiFactAttribute : FactAttribute
{
    public DpapiFactAttribute()
    {
        if (!OperatingSystem.IsWindows()) { Skip = "DPAPI requires Windows."; return; }
        var path = Path.Combine(Path.GetTempPath(), "dpapi-probe-" + Guid.NewGuid().ToString("N"));
        try
        {
            var store = new DpapiSecretStore(path);
            store.Store(ProviderId.OpenAiApi, "probe");
            store.Load(ProviderId.OpenAiApi);
        }
        catch (CryptographicException) { Skip = "The test host cannot access the Windows user profile required by CurrentUser DPAPI."; }
        finally { if (File.Exists(path)) File.Delete(path); }
    }
}
