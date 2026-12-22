#!/bin/sh
# Immutable test CLI. Even the disallowed peers have matching WhoIs data.
case "$*" in
"status --json")
    echo '{"Self":{"UserID":7,"DNSName":"self.test.","TailscaleIPs":["100.64.1.1"]},
      "User":{"7":{"LoginName":"owner"}},"Peer":{
        "a":{"DNSName":"peer.test.","UserID":7,"TailscaleIPs":["100.64.1.2","fd7a:115c:a1e0::2"]},
        "b":{"DNSName":"other.test.","UserID":7,"TailscaleIPs":["100.64.1.4"]},
        "c":{"DNSName":"shared.test.","UserID":7,"Shared":true,"TailscaleIPs":["100.64.1.5"]},
        "d":{"DNSName":"tagged.test.","UserID":7,"Tags":["tag:lab"],"TailscaleIPs":["100.64.1.6"]},
        "e":{"DNSName":"same.first.","UserID":7,"TailscaleIPs":["100.64.1.7"]},
        "f":{"DNSName":"same.second.","UserID":7,"TailscaleIPs":["100.64.1.8"]}
    }}'
    exit 0 ;;
"whois --json 100.64.1.1") name=self.test ;;
"whois --json 100.64.1.2"|"whois --json fd7a:115c:a1e0::2") name=peer.test ;;
"whois --json 100.64.1.4") name=other.test; profile=8 ;;
"whois --json 100.64.1.5") name=shared.test ;;
"whois --json 100.64.1.6") name=tagged.test ;;
"whois --json 100.64.1.7") name=same.first ;;
"whois --json 100.64.1.8") name=same.second ;;
*) exit 1 ;;
esac
printf '{"Node":{"Name":"%s.","User":7},"UserProfile":{"ID":%s,"LoginName":"owner"}}\n' "$name" "${profile:-7}"
