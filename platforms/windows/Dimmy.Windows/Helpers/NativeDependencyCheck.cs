using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Globalization;
using System.Runtime.InteropServices;
using System.Text;

namespace Dimmy.Windows.Helpers;

internal enum MissingDependency { VcRuntime, VulkanLoader }

/// <summary>
/// dimmy_lib.dll cannot load without the DLLs it imports, and when it
/// cannot load Dimmy dies before it can say why — and with it the crash
/// reporter, which lives in the same DLL. Two imports are not ours to ship:
/// - the Microsoft VC++ runtime (dimmy_lib, llama, ggml). Velopack's Setup
///   installs it (`--framework vcredist143-x64`), but that fails with no
///   network, on a managed PC, and never happens for the portable zip;
/// - vulkan-1.dll (whisper's Vulkan backend is linked into dimmy_lib), which
///   comes with the graphics driver, not with Windows: a virtual machine or
///   a PC on the basic display driver has none.
/// Runs before WinUI, so the only UI is a plain MessageBox.
/// </summary>
internal static class NativeDependencyCheck
{
    private static readonly string[] VcDlls = { "vcruntime140.dll", "vcruntime140_1.dll", "msvcp140.dll" };

    // The release DLL is linked with MSVC >= 14.40; a runtime older than
    // that crashes in std::mutex::lock (the 17.10 constexpr-mutex change).
    private static readonly Version VcMinimum = new(14, 40);

    internal const string VcDownloadUrl = "https://aka.ms/vs/17/release/vc_redist.x64.exe";

    /// <summary>Null when everything loads, otherwise what is missing and why.</summary>
    internal static (MissingDependency Kind, string Detail)? Find()
    {
        var found = new List<(string, Version?)>();
        foreach (var name in VcDlls)
            found.Add((name, LoadedVersion(name)));
        var vc = VcVerdict(found);
        if (vc is not null) return (MissingDependency.VcRuntime, vc);

        if (!NativeLibrary.TryLoad("vulkan-1.dll", out _))
            return (MissingDependency.VulkanLoader, "vulkan-1.dll not found");
        return null;
    }

    internal static string? VcVerdict(IReadOnlyList<(string Name, Version? Version)> dlls)
    {
        if (dlls.Count != VcDlls.Length) throw new ArgumentException("one entry per runtime DLL", nameof(dlls));
        foreach (var (name, version) in dlls)
        {
            if (version is null) return $"{name} not found";
            if (version < VcMinimum) return $"{name} {version} is older than {VcMinimum}";
        }
        return null;
    }

    private static Version? LoadedVersion(string name)
    {
        if (!NativeLibrary.TryLoad(name, out var handle)) return null;
        var path = new StringBuilder(1024);
        if (GetModuleFileNameW(handle, path, path.Capacity) == 0) return null;
        var info = FileVersionInfo.GetVersionInfo(path.ToString());
        return new Version(info.FileMajorPart, info.FileMinorPart);
    }

    internal static (string Title, string Body) Text(MissingDependency kind, bool italian) => (kind, italian) switch
    {
        (MissingDependency.VcRuntime, true) => (
            "Dimmy — manca un componente di Windows",
            "Dimmy ha bisogno di Microsoft Visual C++ Redistributable (x64), che su questo PC manca o è troppo vecchio.\n\n" +
            "1. Premi OK per scaricarlo dal sito di Microsoft.\n" +
            "2. Installalo.\n" +
            "3. Apri di nuovo Dimmy.\n\n" +
            "Se il PC è aziendale e l'installazione è bloccata, chiedi al reparto IT di installare " +
            "\"Microsoft Visual C++ Redistributable x64\"."),
        (MissingDependency.VcRuntime, false) => (
            "Dimmy — a Windows component is missing",
            "Dimmy needs the Microsoft Visual C++ Redistributable (x64). It is missing on this PC or too old.\n\n" +
            "1. Press OK to download it from Microsoft.\n" +
            "2. Install it.\n" +
            "3. Open Dimmy again.\n\n" +
            "If this is a company PC and the installation is blocked, ask your IT department to install " +
            "\"Microsoft Visual C++ Redistributable x64\"."),
        (MissingDependency.VulkanLoader, true) => (
            "Dimmy — manca il driver grafico",
            "Dimmy ha bisogno di un driver della scheda video con supporto Vulkan (vulkan-1.dll), che su questo PC manca.\n\n" +
            "1. Installa o aggiorna il driver della scheda video dal sito del produttore (Intel, AMD o NVIDIA).\n" +
            "2. Apri di nuovo Dimmy.\n\n" +
            "Su un PC aziendale o una macchina virtuale, chiedi al reparto IT."),
        (MissingDependency.VulkanLoader, false) => (
            "Dimmy — graphics driver missing",
            "Dimmy needs a graphics driver with Vulkan support (vulkan-1.dll). It is missing on this PC.\n\n" +
            "1. Install or update the graphics driver from the manufacturer (Intel, AMD or NVIDIA).\n" +
            "2. Open Dimmy again.\n\n" +
            "On a company PC or a virtual machine, ask your IT department."),
        _ => throw new ArgumentOutOfRangeException(nameof(kind)),
    };

    /// <summary>Tells the user what is missing; for the VC++ runtime, OK opens Microsoft's download.</summary>
    internal static void ShowDialog(MissingDependency kind)
    {
        bool it = CultureInfo.CurrentUICulture.TwoLetterISOLanguageName == "it";
        var (title, body) = Text(kind, it);
        if (kind == MissingDependency.VcRuntime)
        {
            if (MessageBoxW(IntPtr.Zero, body, title, MB_OKCANCEL | MB_ICONWARNING) == IDOK)
                Process.Start(new ProcessStartInfo(VcDownloadUrl) { UseShellExecute = true });
        }
        else
        {
            MessageBoxW(IntPtr.Zero, body, title, MB_OK | MB_ICONWARNING);
        }
    }

    private const uint MB_OK = 0x0;
    private const uint MB_OKCANCEL = 0x1;
    private const uint MB_ICONWARNING = 0x30;
    private const int IDOK = 1;

    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern int MessageBoxW(IntPtr hWnd, string text, string caption, uint type);

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern uint GetModuleFileNameW(IntPtr module, StringBuilder fileName, int size);
}
