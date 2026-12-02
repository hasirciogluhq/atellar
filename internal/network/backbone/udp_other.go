//go:build !linux

package backbone

import "net"

func listenUDP(port uint16) (*net.UDPConn, error) {
	return net.ListenUDP("udp", &net.UDPAddr{Port: int(port)})
}

func replyOOB([]byte) []byte { return nil }
