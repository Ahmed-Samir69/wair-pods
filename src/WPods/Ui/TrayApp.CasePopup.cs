using WPods.Core;
using WPods.Nearby;

namespace WPods.Ui;

internal sealed partial class TrayApp
{
    private readonly CasePopupState _casePopupState = new();
    private readonly System.Windows.Forms.Timer _casePopupTimer = new() { Interval = 250 };
    private NearbyOffer? _caseOffer;
    private NearbyOffer? _previewOffer;
    private long _previewUntil;
    private long _previewSequence;

    private PopupContent CurrentPopup => PopupContent.Select(_previewOffer, _previewSequence, _offers,
        _caseOffer is { } info && _casePopupState.Address == info.Address
            && _prefs.ShowCasePopup != false && !_adapterUnsupported && _devices.Exists(d => d.Address == info.Address && d.LinkUp) ? info : null,
        _casePopupState.Presentation);

    private IReadOnlyList<NearbyOffer> PopupOffers => CurrentPopup.Offers;

    private void OnCaseUpdated(CaseAdvertisement update) => _ui.Post(_ =>
    {
        if (_exiting) return;
        NearbyOffer? previous = _caseOffer;
        long previousPresentation = _casePopupState.Presentation;
        _casePopupState.Observe(update.Address, update.LidOpen, update.BudInCase, Environment.TickCount64);
        if (_casePopupState.Address == update.Address)
        {
            _caseOffer = new NearbyOffer(update.Address, update.Name, update.Model, update.Batteries, OfferState.Offer);
            _casePopupTimer.Start();
        }
        else if (_casePopupState.Address is null)
        {
            _caseOffer = null;
        }
        if (previous != _caseOffer || previousPresentation != _casePopupState.Presentation) UpdatePopup();
    }, null);

    private void OnCasePopupTimer(object? sender, EventArgs e)
    {
        long now = Environment.TickCount64;
        bool changed = _casePopupState.Expire(now);
        if (_previewOffer is not null && now >= _previewUntil)
        {
            _previewOffer = null;
            changed = true;
        }
        if (_casePopupState.Address is null && _previewOffer is null) _casePopupTimer.Stop();
        if (changed)
        {
            if (_casePopupState.Address is null) _caseOffer = null;
            UpdatePopup();
        }
    }

    private void PreviewPopup()
    {
        _previewOffer = PopupPreview.Demo;
        _previewSequence++;
        _previewUntil = Environment.TickCount64 + CasePopupState.LifetimeMs;
        _casePopupTimer.Start();
        // The sequence explicitly restarts the animation, even while this card is already visible.
        UpdatePopup();
        if (_popupHeight > 0) OnPopupSize(_popupHeight);
    }

    private void DismissPopup(ulong address)
    {
        if (_previewOffer?.Address == address) _previewOffer = null;
        _casePopupState.Dismiss(address);
        if (_caseOffer?.Address == address) _caseOffer = null;
        _nearby.Dismiss(address);
        UpdatePopup();
    }
}
