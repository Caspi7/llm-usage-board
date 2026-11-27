using LlmUsageBoard.Core.Models;

namespace LlmUsageBoard.Core.Providers;

public sealed class GoogleGeminiProvider(HttpClient? client = null) : HttpUsageProvider(ProviderId.GoogleGemini, "Google Gemini", "https://generativelanguage.googleapis.com/v1beta/models", client)
{
    protected override void Authenticate(HttpRequestMessage request, string key) => request.Headers.Add("x-goog-api-key", key);
}
