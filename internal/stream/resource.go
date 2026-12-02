package stream

import (
	"fmt"

	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/reflect/protoreflect"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
)

var kindOneof = (&v1.Resource{}).ProtoReflect().Descriptor().Oneofs().ByName("kind")

// Wrap puts a message into the Resource field of its type.
func Wrap(m proto.Message) *v1.Resource {
	r := &v1.Resource{}
	name := m.ProtoReflect().Descriptor().FullName()
	fields := kindOneof.Fields()
	for i := range fields.Len() {
		if f := fields.Get(i); f.Message().FullName() == name {
			r.ProtoReflect().Set(f, protoreflect.ValueOfMessage(m.ProtoReflect()))
			return r
		}
	}
	panic(fmt.Sprintf("stream: %s is not a Resource kind", name))
}

// Unwrap returns the message inside a Resource and its kind (the oneof field
// name, e.g. "namespace"), or nil and "" for an empty Resource.
func Unwrap(r *v1.Resource) (proto.Message, string) {
	f := r.ProtoReflect().WhichOneof(kindOneof)
	if f == nil {
		return nil, ""
	}
	return r.ProtoReflect().Get(f).Message().Interface(), string(f.Name())
}
