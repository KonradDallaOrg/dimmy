using System;
using Dimmy.Windows.Helpers;
using Xunit;

namespace Dimmy.Windows.Tests;

/// Without the VC++ runtime dimmy_lib.dll cannot load and Dimmy dies
/// before it can say why; the check names what is wrong so the user
/// gets a download link instead.
public class VcRuntimeCheckTests
{
    private static readonly Version Current = new(14, 44);

    [Fact]
    public void A_present_and_recent_runtime_is_usable()
    {
        Assert.Null(VcRuntimeCheck.Verdict(new (string, Version?)[]
        {
            ("vcruntime140.dll", Current),
            ("vcruntime140_1.dll", Current),
            ("msvcp140.dll", Current),
        }));
    }

    [Fact]
    public void A_missing_dll_is_named()
    {
        var problem = VcRuntimeCheck.Verdict(new (string, Version?)[]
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
        var problem = VcRuntimeCheck.Verdict(new (string, Version?)[]
        {
            ("vcruntime140.dll", Current),
            ("vcruntime140_1.dll", Current),
            ("msvcp140.dll", new Version(14, 29)),
        });
        Assert.Equal("msvcp140.dll 14.29 is older than 14.40", problem);
    }

    [Fact]
    public void The_runtime_on_this_machine_is_usable()
    {
        // Every dev box and CI runner has the redist; if this fails, the
        // probe itself is broken, not the machine.
        Assert.Null(VcRuntimeCheck.Problem());
    }
}
