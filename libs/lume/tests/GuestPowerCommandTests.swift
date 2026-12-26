import ArgumentParser
import Testing

@testable import lume

@Test("Graceful guest power commands use the correct shutdown mode and shell escaping")
func guestPowerRemoteCommands() {
  #expect(
    GuestPowerAction.shutdown.remoteCommand(password: "pa'ss")
      == "printf '%s\\n' 'pa'\\''ss' | sudo -S -p '' /bin/sh -c 'nohup /bin/sh -c \"sleep 1; /sbin/shutdown -h now\" >/dev/null 2>&1 &'"
  )
  #expect(
    GuestPowerAction.restart.remoteCommand(password: "lume")
      == "printf '%s\\n' 'lume' | sudo -S -p '' /bin/sh -c 'nohup /bin/sh -c \"sleep 1; /sbin/shutdown -r now\" >/dev/null 2>&1 &'"
  )
}
