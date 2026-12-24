using System;
using System.Collections.Generic;
using System.Threading;
using System.Threading.Tasks;
using Dimmy.Windows.Services;
using Xunit;

namespace Dimmy.Windows.Tests.Services;

public class AudioHealthCheckTests
{
    /// Sentry RUST-15: the probe took up to 6 s inside OnLaunched.
    [Fact]
    public async Task ASlowProbeDoesNotHoldTheCallingThread()
    {
        using var release = new ManualResetEventSlim();
        var problems = new List<string>();

        var caller = Task.Run(() => AudioHealthCheck.RunAsync(
            () => { release.Wait(TimeSpan.FromSeconds(10)); return "{\"has_devices\":false}"; },
            problems.Add).IsCompleted);
        var returned = await Task.WhenAny(caller, Task.Delay(3000)) == caller;
        release.Set();

        Assert.True(returned, "the caller waited for the probe");
        Assert.False(await caller, "the probe was still running when the caller got its thread back");
    }

    [Fact]
    public async Task AProblemIsReportedOnce()
    {
        var problems = new List<string>();
        await AudioHealthCheck.RunAsync(() => "{\"has_devices\":false}", problems.Add);
        Assert.Equal(new[] { "No microphone found" }, problems);
    }

    [Fact]
    public async Task AProbeThatThrowsIsNotAnUnobservedFailure()
    {
        var problems = new List<string>();
        await AudioHealthCheck.RunAsync(() => throw new DllNotFoundException(), problems.Add);
        Assert.Empty(problems);
    }

    [Theory]
    [InlineData(null, null)]
    [InlineData("{\"has_devices\":true,\"can_open_stream\":true,\"error\":null}", null)]
    [InlineData("{\"has_devices\":true,\"can_open_stream\":true,\"selected_available\":false}", null)]
    [InlineData("{\"has_devices\":false,\"error\":\"No audio input device found\"}", "No microphone found")]
    [InlineData("{\"has_devices\":true,\"can_open_stream\":false,\"error\":\"Cannot open audio stream: x\"}", "Cannot open audio stream: x")]
    [InlineData("{\"has_devices\":true,\"can_open_stream\":false,\"error\":null}", "Microphone unavailable")]
    public void ProblemNamesWhatStopsARecording(string? json, string? expected)
        => Assert.Equal(expected, AudioHealthCheck.Problem(json));
}
