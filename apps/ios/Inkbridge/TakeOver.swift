/// What the home screen says after a session ended for `reason`
/// (`Session.endReason()`) on `computer`: "Pad is using Studio now." for
/// the core's "Taken over by Pad.", any other reason as the core wrote it.
/// A pure function, so it can be checked without the app (there is no test
/// target).
func takenOverNotice(reason: String, computer: String) -> String {
    let prefix = "Taken over by "
    let suffix = "."
    guard reason.hasPrefix(prefix), reason.hasSuffix(suffix),
          reason.count > prefix.count + suffix.count else { return reason }
    let tablet = reason.dropFirst(prefix.count).dropLast(suffix.count)
    return "\(tablet) is using \(computer) now."
}
