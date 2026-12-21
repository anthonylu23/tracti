#!/bin/sh
# Immutable test CLI. Answer WhoIs only for the address selected from status.
case "$*" in
"status --json")
    echo '{"Self":{"UserID":7},"User":{"7":{"LoginName":"owner"}},"Peer":{
        "a":{"DNSName":"peer.test.","UserID":7,"TailscaleIPs":["100.64.1.2"]},
        "b":{"DNSName":"other.test.","UserID":7,"TailscaleIPs":["100.64.1.4"]}}}'
    ;;
"whois --json 100.64.1.2")
    echo '{"Node":{"Name":"peer.test.","User":7},"UserProfile":{"ID":7,"LoginName":"owner"}}'
    ;;
"whois --json 100.64.1.4")
    echo '{"Node":{"Name":"other.test.","User":7},"UserProfile":{"ID":8,"LoginName":"owner"}}'
    ;;
*) exit 1 ;;
esac
