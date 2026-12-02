using System;
using Dimmy.Windows.Helpers;
using Xunit;

namespace Dimmy.Windows.Tests;

/// Without the VC++ runtime or the Vulkan loader dimmy_lib.dll cannot load
/// and Dimmy dies before it can say why; the check names what is wrong so
/// the user gets a way out instead.
public class NativeDependencyCheckTests
{
    private static readonly Version Current = new(14, 44);

    [Fact]
    public void A_present_and_recent_runtime_is_usable()
    {
        Assert.Null(NativeDependencyCheck.VcVerdict(new (string, Version?)[]
        {
            ("vcruntime140.dll", Current),
            ("vcruntime140_1.dll", Current),
            ("msvcp140.dll", Current),
        }));
    }

    [Fact]
    public void A_missing_dll_is_named()
    {
        var problem = NativeDependencyCheck.VcVerdict(new (string, Version?)[]
        {
            ("vcruntime140.dll", Current),
            ("vcruntime140_1.dll", null),
            ("msvcp140.dll", Current),
        });
        Assert.Equal("vcruntime140_1.dll not found", problem);
    }

    [Fact]
    public void A_runtime_older_than_the_build_toolset_is_refused()
    {
        var problem = NativeDependencyCheck.VcVerdict(new (string, Version?)[]
        {
            ("vcruntime140.dll", Current),
            ("vcruntime140_1.dll", Current),
            ("msvcp140.dll", new Version(14, 29)),
        });
        Assert.Equal("msvcp140.dll 14.29 is older than 14.40", problem);
    }

    [Fact]
    public void Every_dependency_has_a_message_in_both_languages()
    {
        foreach (var kind in Enum.GetValues<MissingDependency>())
        foreach (var italian in new[] { true, false })
        {
            var (title, body) = NativeDependencyCheck.Text(kind, italian);
            Assert.StartsWith("Dimmy", title);
            Assert.Contains("Dimmy", body);
        }
    }

    [Fact]
    public void Everything_loads_on_this_machine()
    {
        // Every dev box and CI runner has the redist and a Vulkan loader; if
        // this fails, the probe itself is broken, not the machine.
        Assert.Null(NativeDependencyCheck.Find());
    }
}
