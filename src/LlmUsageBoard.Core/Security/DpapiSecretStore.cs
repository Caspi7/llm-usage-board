using System.Security.Cryptography;
using System.Text;
using System.Text.Json;
using LlmUsageBoard.Core.Models;

namespace LlmUsageBoard.Core.Security;

public interface ISecretStore
{
    string? Load(ProviderId providerId);
    bool HasSecret(ProviderId providerId);
    void Store(ProviderId providerId, string secret);
    void Delete(ProviderId providerId);
}

public sealed class DpapiSecretStore : ISecretStore
{
    private static readonly object Gate = new();
    private readonly string _path;
    public DpapiSecretStore(string? path = null) => _path = path ?? Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), "LlmUsageBoard", "secrets.dat");

    public string? Load(ProviderId providerId)
    {
        lock (Gate) return Read().GetValueOrDefault(providerId);
    }
    public bool HasSecret(ProviderId providerId) => !string.IsNullOrWhiteSpace(Load(providerId));
    public void Store(ProviderId providerId, string secret)
    {
        ArgumentException.ThrowIfNullOrWhiteSpace(secret);
        lock (Gate) { var values = Read(); values[providerId] = secret; Write(values); }
    }
    public void Delete(ProviderId providerId)
    {
        lock (Gate) { var values = Read(); if (values.Remove(providerId)) Write(values); }
    }
    private Dictionary<ProviderId, string> Read()
    {
        if (!OperatingSystem.IsWindows()) throw new PlatformNotSupportedException("DPAPI requires Windows.");
        if (!File.Exists(_path)) return new();
        var bytes = ProtectedData.Unprotect(File.ReadAllBytes(_path), null, DataProtectionScope.CurrentUser);
        try { return JsonSerializer.Deserialize<Dictionary<ProviderId, string>>(bytes) ?? new(); }
        finally { CryptographicOperations.ZeroMemory(bytes); }
    }
    private void Write(Dictionary<ProviderId, string> values)
    {
        if (!OperatingSystem.IsWindows()) throw new PlatformNotSupportedException("DPAPI requires Windows.");
        Directory.CreateDirectory(Path.GetDirectoryName(Path.GetFullPath(_path))!);
        var bytes = Encoding.UTF8.GetBytes(JsonSerializer.Serialize(values));
        var temp = _path + "." + Guid.NewGuid().ToString("N") + ".tmp";
        try
        {
            File.WriteAllBytes(temp, ProtectedData.Protect(bytes, null, DataProtectionScope.CurrentUser));
            File.Move(temp, _path, true);
        }
        finally { CryptographicOperations.ZeroMemory(bytes); if (File.Exists(temp)) File.Delete(temp); }
    }
}
