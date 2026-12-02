using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Globalization;
using System.Runtime.InteropServices;
using System.Text;

namespace Dimmy.Windows.Helpers;

/// <summary>
/// dimmy_lib.dll, llama.dll and ggml*.dll import the Microsoft VC++
/// runtime. Velopack's Setup installs it (`--framework vcredist143-x64`),
/// but when that fails (no network, a managed PC, the portable zip) the
/// DLL cannot load and Dimmy dies before it can say why — and with it
/// the crash reporter, which lives in the same DLL. Runs before WinUI,
/// so the only UI is a plain MessageBox.
/// </summary>
internal static class VcRuntimeCheck
{
    private static readonly string[] Dlls = { "vcruntime140.dll", "vcruntime140_1.dll", "msvcp140.dll" };

    // The release DLL is linked with MSVC >= 14.40; a runtime older than
    // that crashes in std::mutex::lock (the 17.10 constexpr-mutex change).
    private static readonly Version Minimum = new(14, 40);

    internal const string DownloadUrl = "https://aka.ms/vs/17/release/vc_redist.x64.exe";

    /// <summary>Null when the runtime is usable, otherwise what is wrong.</summary>
    internal static string? Problem()
    {
        var found = new List<(string, Version?)>();
        foreach (var name in Dlls)
            found.Add((name, LoadedVersion(name)));
        return Verdict(found);
    }

    internal static string? Verdict(IReadOnlyList<(string Name, Version? Version)> dlls)
    {
        if (dlls.Count != Dlls.Length) throw new ArgumentException("one entry per runtime DLL", nameof(dlls));
        foreach (var (name, version) in dlls)
        {
            if (version is null) return $"{name} not found";
            if (version < Minimum) return $"{name} {version} is older than {Minimum}";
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

    /// <summary>Tells the user what is missing; OK opens Microsoft's download.</summary>
    internal static void ShowDownloadDialog()
    {
        bool it = CultureInfo.CurrentUICulture.TwoLetterISOLanguageName == "it";
        string title = it ? "Dimmy — manca un componente di Windows" : "Dimmy — a Windows component is missing";
        string body = it
            ? "Dimmy ha bisogno di Microsoft Visual C++ Redistributable (x64), che su questo PC manca o è troppo vecchio.\n\n" +
              "1. Premi OK per scaricarlo dal sito di Microsoft.\n" +
              "2. Installalo.\n" +
              "3. Apri di nuovo Dimmy.\n\n" +
              "Se il PC è aziendale e l'installazione è bloccata, chiedi al reparto IT di installare " +
              "\"Microsoft Visual C++ Redistributable x64\"."
            : "Dimmy needs the Microsoft Visual C++ Redistributable (x64). It is missing on this PC or too old.\n\n" +
              "1. Press OK to download it from Microsoft.\n" +
              "2. Install it.\n" +
              "3. Open Dimmy again.\n\n" +
              "If this is a company PC and the installation is blocked, ask your IT department to install " +
              "\"Microsoft Visual C++ Redistributable x64\".";

        if (MessageBoxW(IntPtr.Zero, body, title, MB_OKCANCEL | MB_ICONWARNING) == IDOK)
            Process.Start(new ProcessStartInfo(DownloadUrl) { UseShellExecute = true });
    }

    private const uint MB_OKCANCEL = 0x1;
    private const uint MB_ICONWARNING = 0x30;
    private const int IDOK = 1;

    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern int MessageBoxW(IntPtr hWnd, string text, string caption, uint type);

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern uint GetModuleFileNameW(IntPtr module, StringBuilder fileName, int size);
}
