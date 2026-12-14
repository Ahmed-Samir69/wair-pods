using System.Text.Json;
using WPods.Nearby;

namespace WPods.Ui;

/// <summary>The source owns the presentation mode. Record equality must never change connection actions.</summary>
internal sealed record PopupContent(IReadOnlyList<NearbyOffer> Offers, bool Information, bool Preview, long Presentation)
{
    public static PopupContent Select(NearbyOffer? preview, long previewPresentation, IReadOnlyList<NearbyOffer> nearby,
        NearbyOffer? information, long casePresentation) => preview is not null ? new([preview], true, true, previewPresentation)
        : nearby.Count > 0 ? new(nearby, false, false, 0)
        : information is not null ? new([information], true, false, casePresentation)
        : new([], false, false, 0);

    public void WriteTo(Utf8JsonWriter writer)
    {
        writer.WriteStartArray("offers");
        foreach (NearbyOffer offer in Offers)
        {
            MessageWriter.WriteOffer(writer, offer, Information, Preview, Presentation);
        }
        writer.WriteEndArray();
    }
}
