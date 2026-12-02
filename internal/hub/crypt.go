package hub

import (
	"bytes"
	"context"
	"crypto/aes"
	"crypto/cipher"
	"crypto/rand"
	"crypto/sha256"
	"errors"
	"fmt"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
	"github.com/hasirciogluhq/atellar/internal/store"
)

// crypter is AES-256-GCM envelope encryption: every value gets its own data
// key, sealed with a key-encryption key from the Hub config. The sealed form
// is "atl1" | kek id (4) | sealed data key | sealed value, so values written
// under an older key still open after rotation and are re-sealed on start.
type crypter struct {
	keys [][]byte
}

var magic = []byte("atl1")

const kidLen = 4

func newCrypter(keys [][]byte) (*crypter, error) {
	if len(keys) == 0 {
		return nil, errors.New("a secret key is required")
	}
	for _, k := range keys {
		if len(k) != 32 {
			return nil, fmt.Errorf("secret keys must be 32 bytes, got %d", len(k))
		}
	}
	return &crypter{keys: keys}, nil
}

func kid(key []byte) []byte {
	sum := sha256.Sum256(key)
	return sum[:kidLen]
}

func gcm(key []byte) cipher.AEAD {
	block, _ := aes.NewCipher(key)
	aead, _ := cipher.NewGCM(block)
	return aead
}

func seal(key, plain []byte) []byte {
	aead := gcm(key)
	nonce := make([]byte, aead.NonceSize())
	_, _ = rand.Read(nonce)
	return aead.Seal(nonce, nonce, plain, nil)
}

func open(key, sealed []byte) ([]byte, error) {
	aead := gcm(key)
	if len(sealed) < aead.NonceSize() {
		return nil, errors.New("sealed value too short")
	}
	return aead.Open(nil, sealed[:aead.NonceSize()], sealed[aead.NonceSize():], nil)
}

func (c *crypter) seal(plain []byte) []byte {
	dek := make([]byte, 32)
	_, _ = rand.Read(dek)
	sealedDEK := seal(c.keys[0], dek)
	out := append(append([]byte{}, magic...), kid(c.keys[0])...)
	out = append(out, byte(len(sealedDEK)))
	out = append(out, sealedDEK...)
	return append(out, seal(dek, plain)...)
}

func (c *crypter) open(sealed []byte) ([]byte, error) {
	if !bytes.HasPrefix(sealed, magic) || len(sealed) < len(magic)+kidLen+1 {
		return nil, errors.New("not a sealed value")
	}
	id := sealed[len(magic) : len(magic)+kidLen]
	rest := sealed[len(magic)+kidLen:]
	n := int(rest[0])
	if len(rest) < 1+n {
		return nil, errors.New("sealed value too short")
	}
	for _, k := range c.keys {
		if !bytes.Equal(kid(k), id) {
			continue
		}
		dek, err := open(k, rest[1:1+n])
		if err != nil {
			return nil, err
		}
		return open(dek, rest[1+n:])
	}
	return nil, errors.New("sealed with an unknown secret key")
}

// current reports whether a value is sealed with the newest key.
func (c *crypter) current(sealed []byte) bool {
	return bytes.HasPrefix(sealed, magic) && len(sealed) >= len(magic)+kidLen &&
		bytes.Equal(sealed[len(magic):len(magic)+kidLen], kid(c.keys[0]))
}

func (c *crypter) sealSecret(s *v1.Secret) {
	for k, v := range s.Data {
		s.Data[k] = c.seal(v)
	}
}

func (c *crypter) openSecret(s *v1.Secret) error {
	for k, v := range s.Data {
		plain, err := c.open(v)
		if err != nil {
			return fmt.Errorf("secret %s/%s key %s: %w", s.GetMeta().GetNamespace(), s.GetMeta().GetName(), k, err)
		}
		s.Data[k] = plain
	}
	return nil
}

// reencryptSecrets re-seals values written under an older secret key, and
// the CA key, after a key rotation.
func (h *Hub) reencryptSecrets(ctx context.Context) error {
	if len(h.crypt.keys) == 1 {
		return nil
	}
	keys, err := h.store.ListKeys(ctx, "pki/ca.key")
	if err != nil {
		return err
	}
	if v, ok := keys["pki/ca.key"]; ok && !h.crypt.current(v) {
		plain, err := h.crypt.open(v)
		if err != nil {
			return err
		}
		if err := h.store.SetKey(ctx, "pki/ca.key", h.crypt.seal(plain), 0); err != nil {
			return err
		}
	}
	secrets := store.Table[*v1.Secret]{S: h.store, Kind: store.Secrets}
	all, err := secrets.List(ctx, store.ListOptions{})
	if err != nil {
		return err
	}
	for _, s := range all {
		stale := false
		for _, v := range s.Data {
			stale = stale || !h.crypt.current(v)
		}
		if !stale {
			continue
		}
		if err := h.crypt.openSecret(s); err != nil {
			return err
		}
		h.crypt.sealSecret(s)
		if _, err := secrets.Update(ctx, s); err != nil {
			return err
		}
	}
	return nil
}
