namespace WPods.Ui;

/// <summary>UI-thread policy: one opening, one presentation. No Bluetooth or window dependencies.</summary>
internal sealed class CasePopupState
{
    public const long LifetimeMs = 12_000;
    // Match NearbyService's 45-second absence window, including adverts with both buds outside.
    private readonly Dictionary<ulong, (bool Open, long Seen)> _open = [];
    private long _deadline;

    public ulong? Address { get; private set; }
    public long Presentation { get; private set; }

    public void Observe(ulong address, bool lidOpen, bool budInCase, long now)
    {
        var previous = _open.GetValueOrDefault(address);
        bool wasOpen = previous.Open && now - previous.Seen < 45_000;
        _open[address] = (budInCase ? lidOpen : wasOpen, now);
        // Lid flags are unreliable once both buds have left the case.
        if (!budInCase) return;
        if (!lidOpen)
        {
            Dismiss(address);
        }
        else if (!wasOpen)
        {
            Address = address;
            Presentation++;
            _deadline = now + LifetimeMs;
        }
    }

    public void Dismiss(ulong address)
    {
        if (Address == address) Address = null;
    }

    public bool Expire(long now)
    {
        if (Address is null || now < _deadline) return false;
        Address = null;
        return true;
    }
}
