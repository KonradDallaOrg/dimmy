using System;
using System.Text.Json;
using System.Threading.Tasks;
using Dimmy.Windows.ViewModels;

namespace Dimmy.Windows.Services;

/// <summary>
/// The launch check of the microphone. The probe opens a capture stream, which
/// takes 1 to 6 s on real machines (audio drivers, Bluetooth), so it never runs
/// on the UI thread: there it delayed the pill and the shortcut by as much, and
/// was the largest part of the launch freezes in Sentry RUST-15.
/// </summary>
public static class AudioHealthCheck
{
    /// <summary>Run <paramref name="probe"/> and hand what is wrong to
    /// <paramref name="onProblem"/>, which must marshal to the UI thread.</summary>
    public static Task RunAsync(Func<string?> probe, Action<string> onProblem)
    {
        ArgumentNullException.ThrowIfNull(probe);
        ArgumentNullException.ThrowIfNull(onProblem);
        return Task.Run(() =>
        {
            try
            {
                if (Problem(probe()) is { } problem) onProblem(problem);
            }
            catch (Exception ex)
            {
                AppViewModel.Log?.Invoke($"check failed: {ex.GetType().Name}: {ex.Message}", "AudioHealth");
            }
        });
    }

    /// <summary>What to tell the user about the core's health JSON, or null
    /// when a dictation can record.</summary>
    public static string? Problem(string? json)
    {
        if (string.IsNullOrEmpty(json)) return null;
        using var doc = JsonDocument.Parse(json);
        var r = doc.RootElement;
        bool Flag(string name) => r.TryGetProperty(name, out var v) && v.ValueKind == JsonValueKind.True;

        if (!Flag("has_devices")) return "No microphone found";
        if (Flag("can_open_stream")) return null;
        return r.TryGetProperty("error", out var e) && e.ValueKind == JsonValueKind.String
            ? e.GetString()
            : "Microphone unavailable";
    }
}
