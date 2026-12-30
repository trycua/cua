import Foundation

/// The one place a run's application metadata is smuggled through the prompt.
///
/// `FRICTION.md` §21 and §41 both ask for `metadata: [String: String]` on
/// `agent_start`, echoed by `agent_list` and `agent_status`. The server does
/// not have it. Until it does, the prompt is the only carrier — the prompt is
/// echoed back as `summary` — and OpenKoalaBots ended up smuggling **two**
/// separate markers (`[openkoalabots:<botID>]` and `[routine]`) through it, both
/// visible to the agent and both needing stripping at every display site, which
/// the live suite caught being missed in exactly one place.
///
/// The SDK does not make that problem go away; it makes it *one* problem.
/// Encoding and stripping happen here and nowhere else, the marker is a single
/// trailing comment rather than a prefix in the sentence the agent reads, and
/// every `summary` the SDK publishes has already been through `strip`.
public enum RunMetadata {
    /// Recognisable, greppable, and last — so an agent reading the prompt meets
    /// the instruction first and the bookkeeping after it.
    static let openMarker = "<!--cua-spaces-meta:"
    static let closeMarker = "-->"

    /// The prompt as it should be sent. A prompt that itself ends in a marker
    /// (pasted from another run, or written by someone else) gets an empty one
    /// after it, so its text is never read back as this run's metadata.
    public static func encode(prompt: String, metadata: [String: String]) -> String {
        guard !metadata.isEmpty || trailingMarker(in: prompt) != nil else { return prompt }
        let pairs = metadata.keys.sorted().map { "\(escape($0))=\(escape(metadata[$0]!))" }
        return prompt + "\n\n" + openMarker + pairs.joined(separator: ";") + closeMarker
    }

    /// The metadata carried by a prompt echo (a `summary`), if any.
    public static func decode(from text: String) -> [String: String] {
        guard let marker = trailingMarker(in: text) else { return [:] }
        let body = String(text[marker.body])
        var out: [String: String] = [:]
        for pair in body.split(separator: ";") {
            guard let eq = pair.firstIndex(of: "=") else { continue }
            out[unescape(String(pair[..<eq]))] = unescape(String(pair[pair.index(after: eq)...]))
        }
        return out
    }

    /// The text with the marker removed, for anything a person will read.
    public static func strip(_ text: String) -> String {
        guard let marker = trailingMarker(in: text) else { return text }
        return text[..<marker.start].trimmingCharacters(in: .whitespacesAndNewlines)
    }

    /// The marker the SDK wrote: the last one, with nothing after it. Any
    /// earlier one is part of the prompt, which anybody may have written.
    private static func trailingMarker(in text: String) -> (start: String.Index, body: Range<String.Index>)? {
        guard let open = text.range(of: openMarker, options: .backwards),
              let close = text.range(of: closeMarker, range: open.upperBound..<text.endIndex),
              text[close.upperBound...].allSatisfy(\.isWhitespace)
        else { return nil }
        return (open.lowerBound, open.upperBound..<close.lowerBound)
    }

    private static func escape(_ s: String) -> String {
        s.replacingOccurrences(of: "%", with: "%25")
            .replacingOccurrences(of: ";", with: "%3B")
            .replacingOccurrences(of: "=", with: "%3D")
            .replacingOccurrences(of: "-->", with: "%2D%2D%3E")
            // A value holding the open marker would be taken for the marker itself.
            .replacingOccurrences(of: "<!--", with: "%3C%21--")
    }

    private static func unescape(_ s: String) -> String {
        s.replacingOccurrences(of: "%3C%21--", with: "<!--")
            .replacingOccurrences(of: "%2D%2D%3E", with: "-->")
            .replacingOccurrences(of: "%3D", with: "=")
            .replacingOccurrences(of: "%3B", with: ";")
            .replacingOccurrences(of: "%25", with: "%")
    }
}
