import ArgumentParser
import Testing

@testable import lume

@Test("Graceful guest power commands use the correct shutdown mode and hold no password")
func guestPowerRemoteCommands() {
  #expect(
    GuestPowerAction.shutdown.remoteCommand
      == "sudo -S -p '' /bin/sh -c 'nohup /bin/sh -c \"sleep 1; /sbin/shutdown -h now\" >/dev/null 2>&1 &'"
  )
  #expect(
    GuestPowerAction.restart.remoteCommand
      == "sudo -S -p '' /bin/sh -c 'nohup /bin/sh -c \"sleep 1; /sbin/shutdown -r now\" >/dev/null 2>&1 &'"
  )
}
