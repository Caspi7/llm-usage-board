using System.Diagnostics;
using System.Globalization;
using System.Numerics;
using System.Security.Cryptography;
using System.Text.Json;
using System.Text.RegularExpressions;

namespace LlmUsageBoard.Core.Services;

public sealed record GitHubRelease(string Version, string InstallerName, Uri InstallerUrl, string Sha256);

public sealed class GitHubUpdaterService
{
    private static readonly HttpClient SharedClient = new() { Timeout = TimeSpan.FromMinutes(10) };
    private readonly HttpClient _client;
    private readonly string _owner;
    private readonly string _repository;
    private readonly Dictionary<string, string> _verified = new(StringComparer.OrdinalIgnoreCase);
    public GitHubUpdaterService(string owner, string repository, HttpClient? client = null)
    {
        if (!Regex.IsMatch(owner, @"^[\w.-]+$") || !Regex.IsMatch(repository, @"^[\w.-]+$")) throw new ArgumentException("Invalid GitHub repository.");
        (_owner, _repository, _client) = (owner, repository, client ?? SharedClient);
    }
    private async Task<HttpResponseMessage> GetAsync(Uri uri, CancellationToken token)
    {
        if (uri.Scheme != Uri.UriSchemeHttps) throw new InvalidDataException("Update URLs must use HTTPS.");
        using var request = new HttpRequestMessage(HttpMethod.Get, uri);
        request.Headers.UserAgent.ParseAdd("LlmUsageBoard/1.0");
        var response = await _client.SendAsync(request, HttpCompletionOption.ResponseHeadersRead, token).ConfigureAwait(false);
        if (!response.IsSuccessStatusCode) { response.Dispose(); throw new HttpRequestException("Update request failed."); }
        return response;
    }
    public async Task<GitHubRelease?> CheckForUpdatesAsync(string currentVersion, CancellationToken cancellationToken = default)
    {
        using var response = await GetAsync(new($"https://api.github.com/repos/{_owner}/{_repository}/releases/latest"), cancellationToken).ConfigureAwait(false);
        using var doc = JsonDocument.Parse(await response.Content.ReadAsStringAsync(cancellationToken).ConfigureAwait(false));
        var root = doc.RootElement;
        var version = root.GetProperty("tag_name").GetString()!;
        if (CompareSemVer(version, currentVersion) <= 0 || root.GetProperty("draft").GetBoolean() || root.GetProperty("prerelease").GetBoolean()) return null;
        var assets = root.GetProperty("assets").EnumerateArray().ToArray();
        var installers = assets.Where(a => a.GetProperty("name").GetString()!.EndsWith(".exe", StringComparison.OrdinalIgnoreCase)).ToArray();
        if (installers.Length != 1) throw new InvalidDataException("Expected one installer asset in the release.");
        var installer = installers[0];
        var name = installer.GetProperty("name").GetString()!;
        if (Path.GetFileName(name) != name || name.Contains('\\')) throw new InvalidDataException("Invalid installer name.");
        string? hash = installer.TryGetProperty("digest", out var digest) && digest.ValueKind == JsonValueKind.String && digest.GetString()!.StartsWith("sha256:", StringComparison.OrdinalIgnoreCase) ? digest.GetString()![7..] : null;
        if (hash is null)
        {
            var checksum = assets.FirstOrDefault(a => string.Equals(a.GetProperty("name").GetString(), name + ".sha256", StringComparison.OrdinalIgnoreCase));
            if (checksum.ValueKind == JsonValueKind.Undefined) throw new InvalidDataException("The release does not supply a SHA-256 checksum.");
            using var checksumResponse = await GetAsync(new(checksum.GetProperty("browser_download_url").GetString()!), cancellationToken).ConfigureAwait(false);
            hash = (await checksumResponse.Content.ReadAsStringAsync(cancellationToken).ConfigureAwait(false)).Split((char[]?)null, StringSplitOptions.RemoveEmptyEntries).FirstOrDefault();
        }
        ValidateHash(hash);
        return new(version, name, new(installer.GetProperty("browser_download_url").GetString()!), hash!);
    }
    public async Task<string> DownloadInstallerAsync(GitHubRelease release, string destinationDirectory, IProgress<double>? progress = null, CancellationToken cancellationToken = default)
    {
        ValidateHash(release.Sha256);
        if (Path.GetFileName(release.InstallerName) != release.InstallerName || release.InstallerName.Contains('\\') || !release.InstallerName.EndsWith(".exe", StringComparison.OrdinalIgnoreCase)) throw new InvalidDataException("Invalid installer name.");
        Directory.CreateDirectory(destinationDirectory);
        var destination = Path.GetFullPath(Path.Combine(destinationDirectory, release.InstallerName));
        var temp = destination + "." + Guid.NewGuid().ToString("N") + ".tmp";
        try
        {
            using var response = await GetAsync(release.InstallerUrl, cancellationToken).ConfigureAwait(false);
            await using var input = await response.Content.ReadAsStreamAsync(cancellationToken).ConfigureAwait(false);
            using var hash = IncrementalHash.CreateHash(HashAlgorithmName.SHA256);
            long downloaded = 0;
            var length = response.Content.Headers.ContentLength;
            progress?.Report(0);
            await using (var output = File.Create(temp))
            {
                var buffer = new byte[81920];
                int read;
                while ((read = await input.ReadAsync(buffer, cancellationToken).ConfigureAwait(false)) != 0)
                {
                    await output.WriteAsync(buffer.AsMemory(0, read), cancellationToken).ConfigureAwait(false);
                    hash.AppendData(buffer, 0, read);
                    downloaded += read;
                    if (length > 0) progress?.Report(Math.Min(.99, (double)downloaded / length.Value));
                }
            }
            if (!CryptographicOperations.FixedTimeEquals(hash.GetHashAndReset(), Convert.FromHexString(release.Sha256))) throw new InvalidDataException("Installer SHA-256 verification failed.");
            cancellationToken.ThrowIfCancellationRequested();
            File.Move(temp, destination, true);
            lock (_verified) _verified[destination] = release.Sha256;
            progress?.Report(1);
            return destination;
        }
        finally { if (File.Exists(temp)) File.Delete(temp); }
    }
    public Process LaunchInstaller(string installerPath)
    {
        installerPath = Path.GetFullPath(installerPath);
        string expected;
        lock (_verified) expected = _verified.GetValueOrDefault(installerPath) ?? throw new InvalidOperationException("Download and verify the installer first.");
        using (var stream = File.OpenRead(installerPath))
            if (!CryptographicOperations.FixedTimeEquals(SHA256.HashData(stream), Convert.FromHexString(expected))) throw new InvalidDataException("The installer changed after verification.");
        return Process.Start(new ProcessStartInfo(installerPath) { Arguments = "/VERYSILENT /SUPPRESSMSGBOXES /NORESTART", UseShellExecute = true }) ?? throw new InvalidOperationException("Could not start the installer.");
    }
    private static void ValidateHash(string? hash)
    {
        if (hash is null || !Regex.IsMatch(hash, @"\A[0-9a-fA-F]{64}\z")) throw new InvalidDataException("A valid SHA-256 checksum is required.");
    }
    public static int CompareSemVer(string left, string right)
    {
        static (BigInteger[] Core, string[] Pre) Parse(string value)
        {
            var match = Regex.Match(value, @"\Av?(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?\z");
            if (!match.Success) throw new FormatException("Invalid semantic version.");
            var pre = match.Groups[4].Success ? match.Groups[4].Value.Split('.') : Array.Empty<string>();
            if (pre.Any(p => p.Length > 1 && p[0] == '0' && p.All(char.IsAsciiDigit))) throw new FormatException("Numeric prerelease identifiers cannot have leading zeroes.");
            return (Enumerable.Range(1, 3).Select(i => BigInteger.Parse(match.Groups[i].Value, CultureInfo.InvariantCulture)).ToArray(), pre);
        }
        var a = Parse(left); var b = Parse(right);
        for (var i = 0; i < 3; i++) { var c = a.Core[i].CompareTo(b.Core[i]); if (c != 0) return c; }
        if (a.Pre.Length == 0 || b.Pre.Length == 0) return a.Pre.Length == b.Pre.Length ? 0 : a.Pre.Length == 0 ? 1 : -1;
        for (var i = 0; i < Math.Min(a.Pre.Length, b.Pre.Length); i++)
        {
            var x = a.Pre[i]; var y = b.Pre[i];
            var xn = x.All(char.IsAsciiDigit); var yn = y.All(char.IsAsciiDigit);
            var c = xn && yn ? BigInteger.Parse(x, CultureInfo.InvariantCulture).CompareTo(BigInteger.Parse(y, CultureInfo.InvariantCulture)) : xn != yn ? xn ? -1 : 1 : string.CompareOrdinal(x, y);
            if (c != 0) return c;
        }
        return a.Pre.Length.CompareTo(b.Pre.Length);
    }
}
