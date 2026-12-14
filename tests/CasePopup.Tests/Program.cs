using WPods.Ui;
using WPods.Core;
using WPods.Nearby;
using System.Text.Json;

int count = 0;
void Check(bool condition, string message)
{
    if (!condition) throw new InvalidOperationException(message);
    count++;
}

var state = new CasePopupState();
state.Observe(1, false, true, 0);
Check(state.Address is null, "Closed case must stay hidden");
state.Observe(1, true, true, 100);
Check(state.Address == 1, "Opening with a bud in case must show");
state.Observe(1, true, true, 200);
Check(!state.Expire(12_099), "Updates must retain the original deadline");
Check(state.Expire(12_100) && state.Address is null, "Popup must expire after 12 seconds");
state.Observe(1, true, true, 12_200);
Check(state.Address is null, "Repeated adverts must not reopen an expired popup");
state.Observe(1, false, true, 12_300);
state.Observe(1, true, true, 12_400);
Check(state.Address == 1, "A genuine close/open must reopen");
state.Dismiss(1);
state.Observe(1, true, true, 12_500);
Check(state.Address is null, "Dismissal must last until next opening");
state.Observe(2, true, true, 12_600);
Check(state.Address == 2, "A different pair may show");
state.Observe(1, false, true, 12_700);
Check(state.Address == 2, "Closing another pair must not hide the active pair");
state.Observe(2, false, false, 12_800);
Check(state.Address == 2, "Ignore ambiguous lid flags with both buds outside");
state.Observe(2, false, true, 12_900);
Check(state.Address is null, "A reliable close must hide");
state.Observe(3, true, false, 13_000);
Check(state.Address is null, "Do not open on buds-only adverts");
state.Observe(3, true, true, 13_100);
Check(state.Address == 3, "First reliable opening may show");
state.Dismiss(99);
Check(state.Address == 3, "Dismissal of another pair must not hide this one");
state.Dismiss(3);
state.Observe(3, true, true, 13_200);
Check(state.Address is null, "Fresh adverts must preserve dismissal");
state.Observe(3, true, true, 60_000);
Check(state.Address == 3, "After 45 seconds unseen, an open case is a new arrival");
state.Dismiss(3);
state.Observe(3, true, false, 90_000);
state.Observe(3, true, true, 100_000);
Check(state.Address is null, "Buds-out adverts still count as presence");

// Reproduce the actual BLE event order: a normal offer and a value-equal informational snapshot coexist.
NearbyOffer ordinary = PopupPreview.Demo with { Address = 123 };
NearbyOffer equalInformation = ordinary with { };
Check(ordinary == equalInformation && !ReferenceEquals(ordinary, equalInformation), "Regression fixture must be value-equal records");
var writer = new MessageWriter();
PopupContent.Select(null, 0, [ordinary], equalInformation, 4).WriteTo(writer.Begin("offers"));
using (JsonDocument doc = JsonDocument.Parse(writer.End()))
{
    JsonElement offer = doc.RootElement.GetProperty("offers")[0];
    Check(!offer.GetProperty("information").GetBoolean(), "Nearby connection offers must never inherit informational mode by value equality");
    Check(!offer.GetProperty("preview").GetBoolean(), "Ordinary nearby offers must not be previews");
}
PopupContent.Select(null, 0, [], equalInformation, 4).WriteTo(writer.Begin("offers"));
using (JsonDocument doc = JsonDocument.Parse(writer.End()))
{
    JsonElement offer = doc.RootElement.GetProperty("offers")[0];
    Check(offer.GetProperty("information").GetBoolean(), "Connected case snapshots must be informational");
    Check(offer.GetProperty("presentation").GetInt64() == 4, "Real opening identity must reach the renderer");
}
PopupContent.Select(ordinary, 8, [ordinary], equalInformation, 4).WriteTo(writer.Begin("offers"));
using (JsonDocument doc = JsonDocument.Parse(writer.End()))
{
    JsonElement offer = doc.RootElement.GetProperty("offers")[0];
    Check(offer.GetProperty("preview").GetBoolean(), "Explicit demo must be labelled simulated");
    Check(offer.GetProperty("presentation").GetInt64() == 8, "Preview replay identity must reach the renderer");
}
Check(PopupContent.Select(null, 0, [], null, 0).Offers.Count == 0, "No eligible sources must hide popup");

var replay = new CasePopupState();
replay.Observe(1, true, true, 0);
long firstPresentation = replay.Presentation;
replay.Observe(1, true, true, 10);
Check(replay.Presentation == firstPresentation, "Battery updates must not restart animation");
replay.Observe(1, false, true, 20);
replay.Observe(1, true, true, 30);
Check(replay.Presentation > firstPresentation, "Real reopen must have a new animation identity");
Check(JsonSerializer.Deserialize("{}", SettingsJson.Default.UiPrefs)!.ShowCasePopup != false, "Existing settings without popup preference must enable the feature");
string savedPrefs = JsonSerializer.Serialize(new UiPrefs { ShowCasePopup = false }, SettingsJson.Default.UiPrefs);
Check(JsonSerializer.Deserialize(savedPrefs, SettingsJson.Default.UiPrefs)!.ShowCasePopup == false, "Disabled popup preference must survive settings serialization");

NearbyOffer available = ordinary with { State = OfferState.Offer };
NearbyOffer automaticallyConnected = available.OnWindowsConnected();
Check(automaticallyConnected.State == OfferState.Connected, "Automatic Windows connection must retain the popup as connected");
Check(automaticallyConnected.Batteries == available.Batteries, "Connection handoff must preserve visible batteries");
NearbyOffer connecting = available with { State = OfferState.Connecting };
Check(connecting.OnWindowsConnected().State == OfferState.Connecting, "Explicit connection must keep its pending state until attach completes");
Check((available with { State = OfferState.Failed }).OnWindowsConnected().State == OfferState.Connected, "A late Windows connection must recover a failed offer");
Check(PopupContent.Select(null, 0, [automaticallyConnected], null, 0).Offers.Count == 1, "Connected offer must remain eligible for the same popup window");
Check(!automaticallyConnected.ShouldHideForLid(false, false), "Buds-out lid flags must not hide a connected popup");
Check(automaticallyConnected.ShouldHideForLid(false, true), "Reliable case closure must still hide a connected popup");
Check(connecting.CompleteConnection(OfferState.Connected, true, false, true) is null, "Case closed during connect must be rechecked when attach finishes");
Check(connecting.CompleteConnection(OfferState.Connected, true, false, false)?.State == OfferState.Connected, "Ambiguous buds-out lid signal must preserve completed connection card");
Check(connecting.CompleteConnection(OfferState.Connected, false, true, true)?.State == OfferState.Failed, "Link lost before attach result must not show a false connected card");
Check(Models.FromModelNumber("A2699")!.Animation == "airpods-pro-2", "Pro2 must select its own animation");
Check(Models.FromModelNumber("A3063")!.Animation == "airpods-pro-3", "Pro3 must not reuse Pro2 artwork");
Check(Models.FromModelNumber("A2565")!.Animation == "airpods-3", "AirPods3 must not reuse the generic first generation artwork");
Check(Models.Unknown.Animation is null, "Unknown hardware must retain the prototype fallback");
PopupContent.Select(ordinary, 1, [], null, 0).WriteTo(writer.Begin("offers"));
using (JsonDocument doc = JsonDocument.Parse(writer.End()))
{
    Check(doc.RootElement.GetProperty("offers")[0].GetProperty("animation").GetString() == "airpods-pro-2", "Selected animation must reach the web renderer");
}
using (var buffer = new MemoryStream())
{
    using (var json = new Utf8JsonWriter(buffer))
    {
        var mainDevice = new KnownDevice(1, "AirPods Pro 2", "A2699", false, true, false, default, default, default);
        MessageWriter.WriteDevice(json, mainDevice, "notConnected", null, new HostSettings(), new PodSettings(), true, true, default);
    }
    using JsonDocument doc = JsonDocument.Parse(buffer.ToArray());
    Check(doc.RootElement.GetProperty("animation").GetString() == "airpods-pro-2", "Main app must receive the same model-specific animation as the popup");
}
Console.WriteLine($"PASS: {count} case-popup lifecycle assertions");
