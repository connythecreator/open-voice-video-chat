# Error codes

This file is generated from `crates/ovvc-frontend/src/errors.rs`.
Do not edit it by hand. Every user-visible failure is shown by its code
and the sentence below; the raw daemon message, which can contain an
identity, a peer id or a path, is never rendered.

The class names the expected cause, not a dismissal. An `operational`
code that recurs without a network, device or OS event is investigated
as an internal defect. A bug can surface as any class.

| Code | Class | Expected cause | Context | Title | What happened | What to do |
| --- | --- | --- | --- | --- | --- | --- |
| `OVVC-E-0001` | bug | internal defect (target zero) | (class fallback) | internal error | Something unexpected failed inside the app. | Open diagnostics and keep the log; this is worth reporting. |
| `OVVC-E-0002` | bug | internal defect (target zero) | audio service | audio helper stopped | The helper that moves audio stopped unexpectedly. | Rejoin the call. If it repeats, report it with the log. |
| `OVVC-E-0003` | bug | internal defect (target zero) | audio pipeline | audio pipeline stopped | Audio processing stopped unexpectedly. | Rejoin the call. If it repeats, report it with the log. |
| `OVVC-E-0004` | bug | internal defect (target zero) | video capture | camera pipeline stopped | The camera or screen source stopped unexpectedly. | Turn the camera off and on again. If it repeats, report it. |
| `OVVC-E-0005` | bug | internal defect (target zero) | storage | local store failed | The local message store could not finish an operation. | Keep the log; this is worth reporting. |
| `OVVC-E-0006` | bug | internal defect (target zero) | reply | unexpected reply | The daemon returned a reply this window did not expect. | Open diagnostics and report this with the log. |
| `OVVC-E-0100` | operational | network, device or operating system | (class fallback) | temporary problem | A temporary condition interrupted something; it can be retried. | Try the action again. |
| `OVVC-E-0101` | operational | network, device or operating system | network | network interrupted | The network connection dropped. | The app reconnects on its own; check the network if it stays down. |
| `OVVC-E-0102` | operational | network, device or operating system | resume network | commune offline | The commune could not be brought back online. | Try going online again from network settings. |
| `OVVC-E-0103` | operational | network, device or operating system | control session | session interrupted | The session with a peer was interrupted. | No action is needed; the session is rebuilt. |
| `OVVC-E-0104` | operational | network, device or operating system | peer lookup | peer unreachable | A peer could not be reached just now. | No action is needed; the app retries. |
| `OVVC-E-0105` | operational | network, device or operating system | audio devices | device unavailable | An audio device is not available right now. | Reconnect the device or pick another in voice settings. |
| `OVVC-E-0106` | operational | network, device or operating system | audio backend | audio system unavailable | The audio system did not open. | Check that an audio service is running, then rejoin. |
| `OVVC-E-0107` | operational | network, device or operating system | audio service | audio restarting | The audio helper is restarting. | No action is needed; wait a moment. |
| `OVVC-E-0108` | operational | network, device or operating system | audio pipeline | audio stopped | Audio processing stopped. | Rejoin the call to start it again. |
| `OVVC-E-0109` | operational | network, device or operating system | webrtc media | call media did not start | The call connected but media did not start. | Leave and rejoin the call. Check the firewall if it repeats. |
| `OVVC-E-0110` | operational | network, device or operating system | rtc signalling | call setup interrupted | Setting up the call was interrupted. | No action is needed; the app retries. |
| `OVVC-E-0111` | operational | network, device or operating system | udp media | media packets blocked | Call packets could not be sent. | Check that the network allows UDP, then rejoin. |
| `OVVC-E-0112` | operational | network, device or operating system | video capture | capture stopped | Camera or screen capture stopped. | Turn the source off and on again. |
| `OVVC-E-0113` | operational | network, device or operating system | voice resync | call catching up | The call is catching up with the other members. | No action is needed. |
| `OVVC-E-0114` | operational | network, device or operating system | voice control | call update delayed | A call update arrived out of date. | No action is needed; the call repairs itself. |
| `OVVC-E-0115` | operational | network, device or operating system | media key | call encryption renegotiating | Call encryption is being renegotiated. | No action is needed; audio resumes when it finishes. |
| `OVVC-E-0116` | operational | network, device or operating system | firewall | incoming connections may be blocked | The firewall may be blocking this machine. | Open diagnostics for the exact firewall command. |
| `OVVC-E-0117` | operational | network, device or operating system | control frame | session update was out of date | A session update arrived out of date. | No action is needed. |
| `OVVC-E-0118` | operational | network, device or operating system | control heartbeat | heartbeat missed | A session heartbeat was missed. | No action is needed; the session recovers. |
| `OVVC-E-0119` | operational | network, device or operating system | voice quality | quality report delayed | A call quality report was delayed. | No action is needed. |
| `OVVC-E-0120` | operational | network, device or operating system | voice state | call state delayed | A call state update was delayed. | No action is needed. |
| `OVVC-E-0121` | operational | network, device or operating system | low bandwidth | connection too slow | The connection cannot carry the selected quality. | Lower the call quality in voice settings. |
| `OVVC-E-0122` | operational | network, device or operating system | storage | local storage unavailable | The local store could not read or write just now. | Check free space and permissions. Diagnostics has the log. |
| `OVVC-E-0123` | operational | network, device or operating system | attachment | file could not be read | A file could not be read from this machine. | Check that the file exists and can be read, then try again. |
| `OVVC-E-0124` | operational | network, device or operating system | files | file could not be opened | The file was saved but could not be opened. | Open it from its folder yourself. Diagnostics has the log. |
| `OVVC-E-0125` | operational | network, device or operating system | invite | invite has no address | The commune has no address a friend can dial yet. | Take the commune online, then create the invite. |
| `OVVC-E-0126` | operational | network, device or operating system | dm call | direct call not available | The direct call could not be reached just now. | Check that the person is online and try again. |
| `OVVC-E-0200` | user | user input | (class fallback) | action not completed | That action could not be completed. | Check the value and try again. |
| `OVVC-E-0201` | user | user input | peer lookup | not found | That person or commune was not found. | Check the invite or the name. |
| `OVVC-E-0202` | user | user input | voice profile | quality not available | That call quality is not available here. | Pick a lower quality in voice settings. |
| `OVVC-E-0203` | user | user input | control frame | request not accepted | That request was not accepted. | Refresh the screen and try again. |
| `OVVC-E-0204` | user | user input | audio devices | device not found | That audio device was not found. | Pick another device in voice settings. |
| `OVVC-E-0205` | user | user input | invite | invite not valid | That invite is not valid or has expired. | Ask for a fresh invite. |
| `OVVC-E-0206` | user | user input | join | commune not joined | The commune could not be joined. | Check the invite and that the host is online. |
| `OVVC-E-0207` | user | user input | attachment | file not sent | That file could not be sent. | Check its size and type, then try again. |
| `OVVC-E-0208` | user | user input | profile | profile change refused | That profile change was refused. | Check the value and try again. |
| `OVVC-E-0209` | user | user input | connect | address not valid | That address is not a dialable multiaddress. | Check the address and try again. |
| `OVVC-E-0210` | user | user input | dm | no commune open | A direct message needs a commune to start from. | Open or join a commune first. |
| `OVVC-E-0211` | user | user input | roles | role name not valid | That role name is empty or too long. | Use a non-empty name within the limit. |
| `OVVC-E-0212` | user | user input | permission | not permitted | Your role does not allow that action. | Ask a commune manager for the permission. |
| `OVVC-E-0213` | user | user input | dm call | direct call not started | That direct call could not be started. | Check that the person is online and try again. |
| `OVVC-E-0214` | user | user input | DM_FRIENDS_ONLY | direct messages are restricted | This person only accepts direct messages from friends. | Send a friend request first, or ask them to allow messages. |
| `OVVC-E-0215` | user | user input | PEER_BLOCKED | person is blocked | This person is on your block list. | Remove the block in privacy settings before messaging. |
| `OVVC-E-0300` | security | protocol or trust boundary | (class fallback) | security check failed | A security check refused something. | No action is needed; the app refuses it safely. |
| `OVVC-E-0301` | security | protocol or trust boundary | control frame | session message refused | A session message did not verify and was refused. | No action is needed. |
| `OVVC-E-0302` | security | protocol or trust boundary | voice control | call message refused | A call message did not verify and was refused. | No action is needed. |
| `OVVC-E-0303` | security | protocol or trust boundary | media key | call encryption did not verify | Call encryption did not verify and media was refused. | Leave and rejoin the call. |
| `OVVC-E-0304` | security | protocol or trust boundary | session | session did not verify | The session did not verify. | No action is needed. |
| `OVVC-E-0305` | security | protocol or trust boundary | invite | invite did not verify | The invite did not verify. | Ask for a fresh invite from the host. |
| `OVVC-E-0400` | policy | commune policy | (class fallback) | commune policy refused | Commune policy refused that action. | Ask a commune manager if it should be allowed. |
| `OVVC-E-0401` | policy | commune policy | voice profile | call quality limited | Commune policy limits call quality. | Pick a lower quality in voice settings. |
| `OVVC-E-0402` | policy | commune policy | roles | role cannot do that | Your role does not allow that action. | Ask a commune manager for the permission. |
| `OVVC-E-0403` | policy | commune policy | permission | not permitted here | That action is not permitted in this commune. | Ask a commune manager if it should be allowed. |
