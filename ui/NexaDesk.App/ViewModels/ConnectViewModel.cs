using System.Collections.ObjectModel;
using CommunityToolkit.Mvvm.ComponentModel;
using CommunityToolkit.Mvvm.Input;
using NexaDesk.Localization;
using NexaDesk.Native;
using NexaDesk.Proto;
using NexaDesk.Services;

namespace NexaDesk.ViewModels;

public sealed partial class RecentDeviceViewModel(ConnectViewModel owner, RecentDevice device, bool paired, string lastSeen)
    : ObservableObject
{
    public RecentDevice Device { get; } = device;
    public string Name => Device.Label.Length > 0 ? Device.Label
        : string.IsNullOrWhiteSpace(Device.Name) ? Address : Device.Name;
    public bool HasPassword => Device.HasPassword;
    /// <summary>AI apps on this computer may operate it (docs/MCP.md §16).</summary>
    public bool AiAllowed => Device.AiAllowed;
    /// <summary>As shown: an ID in groups of three, or the address.</summary>
    public string Address => Texts.NormalizeDeviceId(Device.Address) is { } id
        ? $"ID {Texts.GroupDeviceId(id)}"
        : Device.Address;
    public string HostKey => Device.HostKey;
    public string LastSeen { get; } = lastSeen;

    [ObservableProperty]
    [NotifyPropertyChangedFor(nameof(PairedText))]
    private bool _isPaired = paired;

    public string PairedText => IsPaired ? L.Get("Connect.Paired") : L.Get("Connect.NotPaired");

    [RelayCommand]
    private Task Connect() => owner.ConnectRecentAsync(this);

    [RelayCommand]
    private void Remove() => owner.RemoveRecent(this);

    // ----- the inline editor: name, kept password ---------------------------------------

    [ObservableProperty] private bool _isEditing;
    [ObservableProperty] private string _editLabel = "";
    [ObservableProperty] private string _editPassword = "";
    [ObservableProperty] private bool _forgetPassword;
    [ObservableProperty] private bool _editAiAllowed;
    [ObservableProperty] private string? _editError;

    /// <summary>What the name box shows greyed out: the host's own name.</summary>
    public string HostName => string.IsNullOrWhiteSpace(Device.Name) ? Address : Device.Name;

    [RelayCommand]
    private void Edit()
    {
        EditLabel = Device.Label;
        EditPassword = "";
        ForgetPassword = false;
        EditAiAllowed = Device.AiAllowed;
        EditError = null;
        IsEditing = !IsEditing;
    }

    [RelayCommand]
    private void CancelEdit()
    {
        EditPassword = "";
        IsEditing = false;
    }

    [RelayCommand]
    private async Task SaveEdit()
    {
        var password = ForgetPassword ? null : EditPassword.Length > 0 ? EditPassword : "";
        EditError = await owner.UpdateRecentAsync(this, EditLabel.Trim(), password, ForgetPassword, EditAiAllowed);
        if (EditError == null)
        {
            EditPassword = "";
            IsEditing = false;
        }
    }
}

/// <summary>A NexaDesk host in this machine's tailnet (§4.7), from the Tailscale LocalAPI.</summary>
public sealed partial class TailnetDeviceViewModel(ConnectViewModel owner, TailnetDevice device) : ObservableObject
{
    public TailnetDevice Device { get; } = device;
    public string Name => string.IsNullOrWhiteSpace(Device.Name) ? Device.Address : Device.Name;
    public string Address => Device.Address;
    public string PathText => Device.Direct ? L.Get("Connect.PathDirect") : L.Get("Connect.PathDerp");
    public string Detail => string.IsNullOrEmpty(Device.Os) ? Device.Address : $"{Device.Address} · {Device.Os}";

    [RelayCommand]
    private void Connect() => owner.UseTailnet(this);
}

/// <summary>A NexaDesk host heard on the LAN (§4.11). Unverified: connecting checks it as for a typed address.
/// <paramref name="saved"/> is the saved connection it matches, by device ID (so a new IP address is still
/// recognised) or else by address. A saved one with a kept password or a pairing connects in one click; any
/// other takes its code in the row itself.</summary>
public sealed partial class LanDeviceViewModel(ConnectViewModel owner, LanDevice device, RecentDevice? saved, bool paired)
    : ObservableObject
{
    public LanDevice Device { get; } = device;
    public RecentDevice? Saved { get; } = saved;
    public bool IsPaired { get; } = paired;
    public bool HasPassword => Saved is { HasPassword: true };
    /// <summary>Signs in by itself: a kept password or a pairing.</summary>
    public bool OneClick => HasPassword || IsPaired;
    public bool NeedsCode => !OneClick;
    public string Name => Saved is { Label.Length: > 0 } s ? s.Label
        : string.IsNullOrWhiteSpace(Device.Name) ? Device.Address : Device.Name;
    public string Address => Device.Address;
    public string Detail => string.IsNullOrEmpty(Device.Os) ? Device.Address : $"{Device.Address} · {Device.Os}";
    /// <summary>"已保存密码" or "已配对"; null when it is not saved.</summary>
    public string? Badge => HasPassword ? L.Get("Connect.PasswordSaved") : IsPaired ? L.Get("Connect.Paired") : null;
    public bool HasBadge => Badge != null;

    /// <summary>The code box in the row is open.</summary>
    [ObservableProperty] private bool _isEnteringCode;

    [ObservableProperty]
    [NotifyCanExecuteChangedFor(nameof(ConnectWithCodeCommand))]
    private string _code = "";

    [RelayCommand]
    private async Task Connect()
    {
        if (OneClick && Saved != null) await owner.ConnectSavedAsync(Saved, IsPaired, Device.Address);
        else IsEnteringCode = true;
    }

    bool CanConnectWithCode() => Texts.SignInFor(Code) != null;

    [RelayCommand(CanExecute = nameof(CanConnectWithCode))]
    private void ConnectWithCode()
    {
        if (Texts.SignInFor(Code) is not { } signIn) return;
        owner.ConnectLan(Device.Address, signIn);
        Code = "";
        IsEnteringCode = false;
    }

    [RelayCommand]
    private void CancelCode()
    {
        Code = "";
        IsEnteringCode = false;
    }
}

/// <summary>One dismissible error card on the Connect page.</summary>
public sealed partial class ConnectNoticeViewModel(
    ConnectViewModel owner,
    string key,
    ErrorText content,
    string? address = null,
    string? hostKey = null) : ObservableObject
{
    internal string Key { get; } = key;
    internal string? Address { get; } = address;
    internal string? HostKey { get; } = hostKey;
    public ErrorText Content { get; } = content;
    public string Title => Content.Title;
    public string Detail => Content.Detail;

    [RelayCommand]
    private void Dismiss() => owner.DismissError(this);
}

/// <summary>"连接到设备": address, one-time code, recent devices, and the attempt in flight.</summary>
public sealed partial class ConnectViewModel : ObservableObject
{
    readonly IClientCore _core;
    readonly IRecentStore _store;
    readonly IViewerPrefs _viewerPrefs;
    readonly ISavedPasswords _passwords;
    /// <summary>The password typed for this attempt, to keep if it gets in and keeping was asked.</summary>
    string? _passwordToKeep;
    /// <summary>The saved connection whose kept password this attempt uses.</summary>
    RecentDevice? _usingKept;
    /// <summary>The saved connection this attempt reaches at another address (heard on the LAN or the
    /// tailnet). A device ID it was saved under stays its address: it works from anywhere.</summary>
    RecentDevice? _savedElsewhere;
    readonly IWindowService _windows;
    readonly Func<DateTimeOffset> _now;
    readonly Func<string> _signalServer;
    readonly Func<string> _signalSecret;
    readonly Func<bool> _discoverOnLan;

    /// <summary>A connection by device ID failed on the signaling server's certificate.</summary>
    public event Action<string>? SignalCertificateProblem;
    readonly Dictionary<ulong, SessionViewModel> _sessions = new();
    readonly HashSet<string> _paired = new(StringComparer.OrdinalIgnoreCase);
    List<RecentDevice> _recent;
    ulong _nextTag = 1;
    (ulong Tag, ISession Session, string Address)? _pending;

    public ObservableCollection<RecentDeviceViewModel> Recent { get; } = new();
    public ObservableCollection<TailnetDeviceViewModel> Tailnet { get; } = new();
    public bool HasTailnet => Tailnet.Count > 0;
    public ObservableCollection<LanDeviceViewModel> Lan { get; } = new();
    public bool HasLan => Lan.Count > 0;
    /// <summary>The core is looking (it has sent a list, even an empty one) and discovery is enabled:
    /// the section shows, with "looking…" and why nothing may be found while the list is empty.</summary>
    public bool ShowLan => _discoverOnLan() && _lanHeard != null;
    public bool LanEmpty => ShowLan && Lan.Count == 0;
    /// <summary>The last list the core sent; null until it sends one.</summary>
    IReadOnlyList<LanDevice>? _lanHeard;
    public IReadOnlyCollection<SessionViewModel> Sessions => _sessions.Values;

    /// <summary>This Mac's Tailscale; recommended for anything beyond the LAN.</summary>
    public TailscaleViewModel Tailscale { get; }

    /// <summary>The Tailscale recommendation under the device lists: shown once the core says it is absent.</summary>
    public bool ShowTailscaleAdvice => Tailscale.IsAbsent;

    bool HasServer => _signalServer().Length > 0;

    public string Intro => HasServer
        ? L.Get("Connect.IntroWithId")
        : L.Get("Connect.Intro");

    public string AddressPlaceholder => HasServer
        ? L.Get("Connect.AddressPlaceholderWithId")
        : L.Get("Connect.AddressPlaceholder");

    /// <summary>Asks the view to put the cursor in the code box.</summary>
    public event Action? FocusCodeRequested;

    [ObservableProperty]
    [NotifyCanExecuteChangedFor(nameof(ConnectCommand))]
    [NotifyPropertyChangedFor(nameof(AddressHint))]
    private string _address = "";

    [ObservableProperty]
    [NotifyCanExecuteChangedFor(nameof(ConnectCommand))]
    [NotifyPropertyChangedFor(nameof(CodeHint), nameof(CodeIsPassword))]
    private string _code = "";

    /// <summary>What is typed is a fixed password, not a one-time code: it can be kept.</summary>
    public bool CodeIsPassword => Texts.SignInFor(Code) is ConnectAuth.Password;

    /// <summary>"记住密码": keep the fixed password in the Keychain once it gets in.</summary>
    [ObservableProperty] private bool _rememberPassword;

    [ObservableProperty]
    [NotifyCanExecuteChangedFor(nameof(ConnectCommand))]
    private bool _isConnecting;

    [ObservableProperty] private string _progressText = "";

    /// <summary>Maximum inline error cards kept on the Connect page (newest first).</summary>
    public const int MaxErrors = 3;

    public ObservableCollection<ConnectNoticeViewModel> Errors { get; } = [];
    public ErrorText? Error => Errors.FirstOrDefault()?.Content;

    [ObservableProperty] private string _thisDeviceFingerprint = "—";
    [ObservableProperty] private string? _identityError;

    public bool HasError => Errors.Count > 0;
    public bool HasMultipleErrors => Errors.Count > 1;
    public bool HasRecent => Recent.Count > 0;

    void NotifyErrorsChanged()
    {
        OnPropertyChanged(nameof(Error));
        OnPropertyChanged(nameof(HasError));
        OnPropertyChanged(nameof(HasMultipleErrors));
    }

    static bool SameTarget(string? a, string? b) =>
        !string.IsNullOrEmpty(a) && !string.IsNullOrEmpty(b)
        && string.Equals(a, b, StringComparison.OrdinalIgnoreCase);

    void AddError(string key, ErrorText content, string? address = null, string? hostKey = null)
    {
        for (var i = Errors.Count - 1; i >= 0; i--)
        {
            var e = Errors[i];
            if (string.Equals(e.Key, key, StringComparison.OrdinalIgnoreCase)
                || SameTarget(e.HostKey, hostKey)
                || SameTarget(e.Address, address))
            {
                Errors.RemoveAt(i);
            }
        }
        Errors.Insert(0, new ConnectNoticeViewModel(this, key, content, address, hostKey));
        while (Errors.Count > MaxErrors) Errors.RemoveAt(Errors.Count - 1);
        NotifyErrorsChanged();
    }

    internal void ClearErrorsFor(string? address = null, string? hostKey = null, bool clearForm = true)
    {
        var removed = false;
        for (var i = Errors.Count - 1; i >= 0; i--)
        {
            var e = Errors[i];
            if ((clearForm && e.Key == "connect")
                || SameTarget(e.HostKey, hostKey)
                || SameTarget(e.Address, address))
            {
                Errors.RemoveAt(i);
                removed = true;
            }
        }
        if (removed) NotifyErrorsChanged();
    }

    internal void DismissError(ConnectNoticeViewModel item)
    {
        if (Errors.Remove(item)) NotifyErrorsChanged();
    }

    [RelayCommand]
    private void DismissAllErrors()
    {
        if (Errors.Count == 0) return;
        Errors.Clear();
        NotifyErrorsChanged();
    }

    public string? AddressHint =>
        Address.Length > 0 && Texts.NormalizeTarget(Address) == null
            ? L.Get("Connect.AddressHint")
            : Texts.NormalizeDeviceId(Address) != null && !HasServer
                ? IdNeedsServer
                : null;

    static string IdNeedsServer => L.Get("Connect.IdNeedsServer");

    public string? CodeHint =>
        Code.Length > 0 && Texts.SignInFor(Code) == null ? L.Get("Connect.CodeHint") : null;

    public ConnectViewModel(IClientCore core, IRecentStore store, IWindowService windows, Func<DateTimeOffset>? now = null,
        Func<string>? signalServer = null, TailscaleViewModel? tailscale = null, IViewerPrefs? viewerPrefs = null,
        ISavedPasswords? passwords = null, Func<string>? signalSecret = null, Func<bool>? discoverOnLan = null)
    {
        _signalSecret = signalSecret ?? (() => "");
        _discoverOnLan = discoverOnLan ?? (() => true);
        _viewerPrefs = viewerPrefs ?? new MemoryViewerPrefs();
        _passwords = passwords ?? new MemorySavedPasswords();
        Tailscale = tailscale ?? new TailscaleViewModel(windows);
        Tailscale.Changed += () => OnPropertyChanged(nameof(ShowTailscaleAdvice));
        _core = core;
        _store = store;
        _windows = windows;
        _now = now ?? (() => DateTimeOffset.Now);
        _signalServer = signalServer ?? (() => "");
        _recent = store.Load().OrderByDescending(r => r.LastConnected).ToList();
        RebuildRecent();
        core.EventReceived += OnClientEvent;
    }

    void RebuildRecent()
    {
        RebuildLan();
        Recent.Clear();
        var now = _now();
        foreach (var r in _recent)
            Recent.Add(new RecentDeviceViewModel(this, r, IsPaired(r.HostKey),
                Texts.Ago(DateTimeOffset.FromUnixTimeSeconds(r.LastConnected), now)));
        OnPropertyChanged(nameof(HasRecent));
    }

    bool IsPaired(string key) => key.Length > 0 && _paired.Contains(key);

    /// <summary>Called when the "Look for devices on the local network" setting toggles.</summary>
    public void OnDiscoverOnLanChanged(bool enabled)
    {
        _core.SetLanDiscovery(enabled);
        if (!enabled)
        {
            _lanHeard = null;
            Lan.Clear();
        }
        OnPropertyChanged(nameof(HasLan));
        OnPropertyChanged(nameof(ShowLan));
        OnPropertyChanged(nameof(LanEmpty));
    }

    /// <summary>The LAN list with what is saved for each, saved ones first.</summary>
    void RebuildLan()
    {
        if (_lanHeard == null) return;
        var rows = _lanHeard.Select(d =>
            {
                var saved = SavedFor(d);
                return new LanDeviceViewModel(this, d, saved, saved != null && IsPaired(saved.HostKey));
            })
            .OrderBy(r => r.OneClick ? 0 : r.Saved != null ? 1 : 2)
            .ThenBy(r => r.Name, StringComparer.CurrentCultureIgnoreCase)
            .ToList();
        Lan.Clear();
        foreach (var r in rows) Lan.Add(r);
        OnPropertyChanged(nameof(HasLan));
        OnPropertyChanged(nameof(ShowLan));
        OnPropertyChanged(nameof(LanEmpty));
    }

    /// <summary>The saved connection a heard host is: by the device ID its key gives, else by address.</summary>
    RecentDevice? SavedFor(LanDevice d) =>
        _recent.FirstOrDefault(r => r.HostKey.Length > 0 && d.DeviceId.Length > 0
                                    && string.Equals(DeviceIdOf(r.HostKey), d.DeviceId, StringComparison.OrdinalIgnoreCase))
        ?? _recent.FirstOrDefault(r => r.Address == d.Address);

    /// <summary>A host's device ID from its public key, as nexa-auth's <c>DevicePublicKey::device_id</c>:
    /// the first 16 bytes of SHA-256("nexa/1 device id" ‖ key), in lowercase hex. Empty for a key that is not hex.</summary>
    internal static string DeviceIdOf(string hostKeyHex)
    {
        byte[] key;
        try { key = Convert.FromHexString(hostKeyHex); }
        catch (FormatException) { return ""; }
        var prefix = System.Text.Encoding.ASCII.GetBytes("nexa/1 device id");
        var digest = System.Security.Cryptography.SHA256.HashData([.. prefix, .. key]);
        return Convert.ToHexString(digest, 0, 16).ToLowerInvariant();
    }

    bool CanConnect() => !IsConnecting && Texts.NormalizeTarget(Address) != null && SignIn() != null;

    /// <summary>The code or password typed; with a device ID and nothing typed, a request
    /// the person at the host answers.</summary>
    Proto.ConnectAuth? SignIn() =>
        Code.Length == 0 && Texts.NormalizeDeviceId(Address) != null
            ? new Proto.ConnectAuth.Request()
            : Texts.SignInFor(Code);

    /// <summary>The server setting changed: an ID typed earlier may now be usable.</summary>
    public void OnServerChanged()
    {
        OnPropertyChanged(nameof(AddressHint));
        OnPropertyChanged(nameof(Intro));
        OnPropertyChanged(nameof(AddressPlaceholder));
        ConnectCommand.NotifyCanExecuteChanged();
    }

    [RelayCommand(CanExecute = nameof(CanConnect))]
    private void Connect()
    {
        var address = Texts.NormalizeTarget(Address);
        var signIn = SignIn();
        if (address == null || signIn == null) return;
        Start(address, signIn);
        if (IsConnecting && RememberPassword && signIn is ConnectAuth.Password p) _passwordToKeep = p.Value;
    }

    /// <summary>A saved connection heard on the LAN, at the address it is at now: its kept password,
    /// else its pairing.</summary>
    internal async Task ConnectSavedAsync(RecentDevice saved, bool paired, string address)
    {
        if (IsConnecting) return;
        if (saved.HasPassword && await _passwords.LoadAsync(saved.PasswordAccount) is { } kept)
        {
            if (IsConnecting) return;
            Start(address, new ConnectAuth.Password(kept));
            if (IsConnecting) (_usingKept, _savedElsewhere) = (saved, saved);
            return;
        }
        if (paired && saved.HostKey.Length > 0)
        {
            Start(address, new ConnectAuth.KnownHost(saved.HostKey));
            if (IsConnecting) _savedElsewhere = saved;
            return;
        }
        FillForCode(address);
    }

    /// <summary>A LAN host with the code or password typed in its row.</summary>
    internal void ConnectLan(string address, ConnectAuth signIn)
    {
        if (IsConnecting) return;
        ClearErrorsFor(address: Shown(address));
        Start(address, signIn);
    }

    internal async Task ConnectRecentAsync(RecentDeviceViewModel device)
    {
        if (IsConnecting) return;
        // Its kept password signs in at once. It comes first: it is what the person
        // chose to keep, and the host may have no pairing for this device (it keeps
        // none for its fixed password, and the person there can remove one).
        if (device.HasPassword && await _passwords.LoadAsync(device.Device.PasswordAccount) is { } kept)
        {
            // Another attempt may have started while the Keychain answered.
            if (IsConnecting) return;
            Start(device.Device.Address, new ConnectAuth.Password(kept));
            if (IsConnecting) _usingKept = device.Device;
            return;
        }
        if (device.IsPaired)
        {
            Start(device.Device.Address, new ConnectAuth.KnownHost(device.HostKey));
            return;
        }
        // An ID through the server: ask the person at the host, as with nothing typed.
        if (Texts.NormalizeDeviceId(device.Device.Address) != null && _signalServer().Length > 0)
        {
            Start(device.Device.Address, new ConnectAuth.Request());
            return;
        }
        Address = Texts.NormalizeDeviceId(device.Device.Address) is { } id ? Texts.GroupDeviceId(id) : device.Device.Address;
        Code = "";
        AddError($"target:{Shown(device.Device.Address)}",
            new ErrorText(L.Get("Connect.CodeNeeded"), L.Format("Connect.NotPairedDetail", device.Name)),
            address: Shown(device.Device.Address), hostKey: device.HostKey);
        FocusCodeRequested?.Invoke();
    }

    /// <summary>The editor's changes: a name of the person's own (empty: the host's),
    /// a new password to keep (null: none; empty: leave as it is), or the kept one dropped.
    /// Null when done, else why not.</summary>
    internal async Task<string?> UpdateRecentAsync(RecentDeviceViewModel device, string label, string? password, bool forget,
        bool aiAllowed = false)
    {
        if (password is { Length: > 0 } && Texts.SignInFor(password) is not ConnectAuth.Password)
            return L.Get("Connect.SavedPasswordInvalid");
        var at = _recent.FindIndex(r => r.Address == device.Device.Address && r.HostKey == device.HostKey);
        if (at < 0) return null;
        var entry = _recent[at] with { Label = label };
        if (forget)
        {
            await _passwords.DeleteAsync(entry.PasswordAccount);
            entry = entry with { HasPassword = false };
        }
        else if (password is { Length: > 0 })
        {
            if (await _passwords.SaveAsync(entry.PasswordAccount, password) is { } refused)
                return L.Format("Connect.SavedPasswordFailed", refused);
            entry = entry with { HasPassword = true };
        }
        // The list may have changed while the Keychain answered.
        at = _recent.FindIndex(r => r.Address == device.Device.Address && r.HostKey == device.HostKey);
        if (at < 0) return null;
        entry = _recent[at] with { Label = label, HasPassword = entry.HasPassword, AiAllowed = aiAllowed };
        _recent[at] = entry;
        _store.Save(_recent);
        RebuildRecent();
        return null;
    }

    /// <summary>A tailnet device: a paired one connects at once, anything else needs its code.</summary>
    internal void UseTailnet(TailnetDeviceViewModel device) => UseAddress(device.Address);

    /// <summary>A listed ip:port: one saved at this address with a kept password or a pairing connects at
    /// once, anything else needs its code.</summary>
    internal void UseAddress(string address)
    {
        if (IsConnecting) return;
        var known = _recent.FirstOrDefault(r => r.Address == address && (r.HasPassword || IsPaired(r.HostKey)));
        if (known != null)
        {
            _ = ConnectSavedAsync(known, IsPaired(known.HostKey), address);
            return;
        }
        FillForCode(address);
    }

    /// <summary>The address in the form, and the cursor in the code box.</summary>
    void FillForCode(string address)
    {
        Address = address;
        Code = "";
        ClearErrorsFor(address: Shown(address));
        FocusCodeRequested?.Invoke();
    }

    internal void RemoveRecent(RecentDeviceViewModel device)
    {
        if (device.HasPassword) _ = _passwords.DeleteAsync(device.Device.PasswordAccount);
        _recent.RemoveAll(r => r.Address == device.Device.Address && r.HostKey == device.HostKey);
        _store.Save(_recent);
        RebuildRecent();
    }

    void Start(string address, ConnectAuth auth)
    {
        var shown = Shown(address);
        ClearErrorsFor(address: shown);
        var isId = Texts.NormalizeDeviceId(address) != null;
        var server = _signalServer();
        if (isId && server.Length == 0)
        {
            AddError("connect", new ErrorText(L.Get("Connect.IdNeedsServerTitle"), IdNeedsServer), address: shown);
            return;
        }
        var tag = _nextTag++;
        ISession session;
        try
        {
            session = _core.Connect(new ConnectRequest(address, tag, StreamMode.Balanced, 0, auth, isId ? server : "",
                isId ? _signalSecret() : ""));
        }
        catch (NexaException e)
        {
            AddError($"target:{shown}", new ErrorText(L.Get("Connect.CannotStart"), e.Message), address: shown);
            return;
        }
        _pending = (tag, session, address);
        IsConnecting = true;
        ProgressText = isId ? Texts.Stage(ConnectStage.Resolving, shown) : L.Format("Connect.Connecting", address);
    }

    [RelayCommand]
    private void Cancel()
    {
        if (_pending is not { } p) return;
        _pending = null;
        p.Session.Close();
        IsConnecting = false;
        ProgressText = "";
        _passwordToKeep = null;
        _usingKept = null;
        _savedElsewhere = null;
    }

    public void OnClientEvent(ClientEvent ev)
    {
        if (ev is ReadyEvent ready)
        {
            OnReady(ready);
            return;
        }
        if (ev is TailnetDevicesEvent tailnet)
        {
            Tailscale.Update(tailnet);
            Tailnet.Clear();
            foreach (var d in tailnet.Devices) Tailnet.Add(new TailnetDeviceViewModel(this, d));
            OnPropertyChanged(nameof(HasTailnet));
            return;
        }
        if (ev is LanDevicesEvent lan)
        {
            if (!_discoverOnLan()) return;
            _lanHeard = lan.Devices;
            RebuildLan();
            return;
        }
        if (_pending is { } p && p.Tag == ev.Tag)
        {
            OnPendingEvent(p, ev);
            return;
        }
        if (_sessions.TryGetValue(ev.Tag, out var session)) session.OnEvent(ev);
    }

    void OnReady(ReadyEvent ready)
    {
        IdentityError = string.IsNullOrEmpty(ready.Error) ? null : L.Format("Connect.IdentityError", ready.Error);
        if (!string.IsNullOrEmpty(ready.ThisDeviceKey)) ThisDeviceFingerprint = Texts.Fingerprint(ready.ThisDeviceKey);
        _paired.Clear();
        foreach (var h in ready.Hosts) _paired.Add(h.Key);
        foreach (var r in Recent) r.IsPaired = IsPaired(r.HostKey);
        RebuildLan();
    }

    void OnPendingEvent((ulong Tag, ISession Session, string Address) p, ClientEvent ev)
    {
        switch (ev)
        {
            case ConnectingEvent c:
                ProgressText = Texts.Stage(c.Stage, Shown(p.Address));
                break;
            case ConnectedEvent c:
                _pending = null;
                IsConnecting = false;
                ProgressText = "";
                Code = "";
                ClearErrorsFor(address: Shown(p.Address), hostKey: c.HostKey);
                Remember(p.Address, c);
                var vm = new SessionViewModel(p.Session, c, Shown(p.Address), _now, _viewerPrefs);
                vm.Ended += OnSessionEnded;
                _sessions[p.Tag] = vm;
                _windows.ShowSession(vm);
                break;
            case DisconnectedEvent d:
                _pending = null;
                IsConnecting = false;
                ProgressText = "";
                p.Session.Close();
                _passwordToKeep = null;
                if (d.Reason == DisconnectReason.AuthFailed && _usingKept is { } stale)
                {
                    // The host's password changed: drop the kept one and ask for it again.
                    ForgetKept(stale);
                    Address = Shown(stale.Address);
                    Code = "";
                    AddError($"target:{Shown(stale.Address)}",
                        new ErrorText(L.Get("Connect.SavedPasswordStale"),
                            L.Format("Connect.SavedPasswordStaleDetail", stale.Label.Length > 0 ? stale.Label : stale.Name)),
                        address: Shown(stale.Address), hostKey: stale.HostKey);
                    FocusCodeRequested?.Invoke();
                }
                else if (d.Reason != DisconnectReason.ClosedLocally)
                {
                    var shown = Shown(p.Address);
                    AddError($"target:{shown}", Failure(d.Reason, p.Address, d.Message), address: shown);
                }
                // A self-hosted server's certificate: offer to trust it (then connect again).
                if (d.Reason == DisconnectReason.SignalServer && ServerTrustFlow.IsCertificateProblem(d.Message))
                    SignalCertificateProblem?.Invoke(_signalServer());
                _usingKept = null;
                _savedElsewhere = null;
                break;
            case WarningEvent w:
                ProgressText = Messages.Warning(w);
                break;
        }
    }

    /// <summary>A failure to get through to an address outside any tailnet points at Tailscale.
    /// The library's own reason follows as the last line (a certificate the server's
    /// CA does not sign, a refused request…): the general text alone cannot tell them apart.</summary>
    internal static ErrorText Failure(DisconnectReason reason, string address, string? message = null)
    {
        var e = Texts.Disconnect(reason);
        var unreachable = reason is DisconnectReason.Network or DisconnectReason.TimedOut or DisconnectReason.NoPath;
        var detail = unreachable && !Texts.IsTailnetTarget(address) ? $"{e.Detail}\n{Texts.TailscaleAdvice}" : e.Detail;
        if (!string.IsNullOrWhiteSpace(message)) detail += "\n" + L.Format("Connect.Reason", message.Trim());
        return new ErrorText(e.Title, detail);
    }

    static string Shown(string address) =>
        Texts.NormalizeDeviceId(address) is { } id ? Texts.GroupDeviceId(id) : address;

    void OnSessionEnded(SessionViewModel vm, DisconnectReason reason, string message)
    {
        _sessions.Remove(vm.Session.Tag);
        if (reason == DisconnectReason.ClosedLocally) return;
        var e = Texts.Disconnect(reason);
        var key = !string.IsNullOrEmpty(vm.HostKey) ? $"host:{vm.HostKey}" : $"target:{vm.Address}";
        AddError(key,
            new ErrorText(L.Format("Connect.SessionEnded", vm.HostName, e.Title), e.Detail),
            address: vm.Address, hostKey: vm.HostKey);
    }

    void ForgetKept(RecentDevice device)
    {
        _ = _passwords.DeleteAsync(device.PasswordAccount);
        var at = _recent.FindIndex(r => r.Address == device.Address && r.HostKey == device.HostKey);
        if (at >= 0) _recent[at] = _recent[at] with { HasPassword = false };
        _store.Save(_recent);
        RebuildRecent();
    }

    void Remember(string address, ConnectedEvent c)
    {
        // Reached on the LAN or the tailnet, it stays filed under the device ID it was saved with.
        if (_savedElsewhere is { } saved && saved.HostKey == c.HostKey && Texts.NormalizeDeviceId(saved.Address) != null)
            address = saved.Address;
        _savedElsewhere = null;
        if (c.PairedNow && c.HostKey.Length > 0) _paired.Add(c.HostKey);
        // The person's name for it and its kept password stay with it.
        var before = _recent.FirstOrDefault(r => r.Address == address || (c.HostKey.Length > 0 && r.HostKey == c.HostKey));
        _recent.RemoveAll(r => r.Address == address || (c.HostKey.Length > 0 && r.HostKey == c.HostKey));
        var entry = new RecentDevice(address, c.HostName, c.HostKey, _now().ToUnixTimeSeconds(),
            before?.Label ?? "", before?.HasPassword ?? false, before?.AiAllowed ?? false);
        // Kept under the address before the host's key was known: file it under the key.
        var movedFrom = before is { HasPassword: true } && before.PasswordAccount != entry.PasswordAccount
            ? before.PasswordAccount
            : null;
        var typed = _passwordToKeep;
        _passwordToKeep = null;
        _usingKept = null;
        _recent.Insert(0, entry);
        if (_recent.Count > 20) _recent.RemoveRange(20, _recent.Count - 20);
        _store.Save(_recent);
        RebuildRecent();
        if (movedFrom != null || typed != null) _ = KeepPasswordAsync(entry, movedFrom, typed);
    }

    /// <summary>The Keychain half of <see cref="Remember"/>, which may wait on the person.</summary>
    async Task KeepPasswordAsync(RecentDevice entry, string? movedFrom, string? typed)
    {
        if (movedFrom != null && await _passwords.LoadAsync(movedFrom) is { } moved)
        {
            await _passwords.SaveAsync(entry.PasswordAccount, moved);
            await _passwords.DeleteAsync(movedFrom);
        }
        if (typed == null) return;
        var kept = await _passwords.SaveAsync(entry.PasswordAccount, typed) == null;
        var at = _recent.FindIndex(r => r.Address == entry.Address && r.HostKey == entry.HostKey);
        if (at < 0 || _recent[at].HasPassword == kept) return;
        _recent[at] = _recent[at] with { HasPassword = kept };
        _store.Save(_recent);
        RebuildRecent();
    }

    /// <summary>Ends every session and any attempt in flight.</summary>
    public void CloseAll()
    {
        Cancel();
        foreach (var s in _sessions.Values.ToList()) s.DisconnectCommand.Execute(null);
    }
}
