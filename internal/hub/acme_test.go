package hub

import (
	"strings"
	"testing"
)

func TestCertName(t *testing.T) {
	long := strings.Repeat("a", 60) + ".example.com"
	for _, host := range []string{"example.com", "a-b.c", "a.b-c", long, strings.Repeat("ab.", 80) + "io"} {
		if err := validName(certName(host)); err != nil {
			t.Errorf("certName(%q): %v", host, err)
		}
	}
	if certName("a-b.c") == certName("a.b-c") {
		t.Fatal("different hosts share a name")
	}
	if got := certName("example.com"); !strings.HasPrefix(got, "tls-example-com-") {
		t.Fatalf("certName = %q, want the readable host in it", got)
	}
	if err := validName(challengeName("Supmr7nOx0QClgvq-8IMaRznBiFxTWxZxL8ktzpZQV4")); err != nil {
		t.Fatal(err)
	}
}
