package hub

import (
	"bytes"
	"testing"
)

func TestCrypterRotation(t *testing.T) {
	oldKey, newKey := bytes.Repeat([]byte{1}, 32), bytes.Repeat([]byte{2}, 32)
	old, _ := newCrypter([][]byte{oldKey})
	sealed := old.seal([]byte("hello"))

	rotated, _ := newCrypter([][]byte{newKey, oldKey})
	got, err := rotated.open(sealed)
	if err != nil || string(got) != "hello" {
		t.Fatalf("open after rotation = %q, %v", got, err)
	}
	if rotated.current(sealed) || !rotated.current(rotated.seal([]byte("x"))) {
		t.Fatal("current() is wrong")
	}
	onlyNew, _ := newCrypter([][]byte{newKey})
	if _, err := onlyNew.open(sealed); err == nil {
		t.Fatal("opened a value sealed with a dropped key")
	}
	tampered := append([]byte{}, sealed...)
	tampered[len(tampered)-1] ^= 1
	if _, err := rotated.open(tampered); err == nil {
		t.Fatal("opened a tampered value")
	}
	if _, err := newCrypter([][]byte{[]byte("short")}); err == nil {
		t.Fatal("accepted a short key")
	}
	if _, err := newCrypter(nil); err == nil {
		t.Fatal("accepted no key")
	}
}
