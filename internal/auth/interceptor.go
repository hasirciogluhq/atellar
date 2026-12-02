package auth

import (
	"context"
	"errors"
	"strings"

	"connectrpc.com/connect"
)

// Authenticator maps a bearer credential to a principal; it returns
// ErrInvalid for unknown credentials.
type Authenticator func(ctx context.Context, credential string) (*Principal, error)

// Interceptor authenticates every call except the listed public procedures
// (join calls that carry their own token) and stores the principal in the
// context. Authorization happens in the handlers, which know the namespace.
func Interceptor(authn Authenticator, public ...string) connect.Interceptor {
	return &interceptor{authn: authn, public: public}
}

type interceptor struct {
	authn  Authenticator
	public []string
}

func (i *interceptor) authenticate(ctx context.Context, procedure, header string) (context.Context, error) {
	for _, p := range i.public {
		if p == procedure {
			return ctx, nil
		}
	}
	cred, ok := strings.CutPrefix(header, "Bearer ")
	if !ok || cred == "" {
		return nil, connect.NewError(connect.CodeUnauthenticated, errors.New("missing bearer credential"))
	}
	p, err := i.authn(ctx, cred)
	if errors.Is(err, ErrInvalid) {
		return nil, connect.NewError(connect.CodeUnauthenticated, err)
	}
	if err != nil {
		return nil, connect.NewError(connect.CodeUnavailable, err)
	}
	return WithPrincipal(ctx, p), nil
}

func (i *interceptor) WrapUnary(next connect.UnaryFunc) connect.UnaryFunc {
	return func(ctx context.Context, req connect.AnyRequest) (connect.AnyResponse, error) {
		if req.Spec().IsClient {
			return next(ctx, req)
		}
		ctx, err := i.authenticate(ctx, req.Spec().Procedure, req.Header().Get("Authorization"))
		if err != nil {
			return nil, err
		}
		return next(ctx, req)
	}
}

func (i *interceptor) WrapStreamingClient(next connect.StreamingClientFunc) connect.StreamingClientFunc {
	return next
}

func (i *interceptor) WrapStreamingHandler(next connect.StreamingHandlerFunc) connect.StreamingHandlerFunc {
	return func(ctx context.Context, conn connect.StreamingHandlerConn) error {
		ctx, err := i.authenticate(ctx, conn.Spec().Procedure, conn.RequestHeader().Get("Authorization"))
		if err != nil {
			return err
		}
		return next(ctx, conn)
	}
}

// Bearer adds a credential to every outgoing call of a client.
func Bearer(credential func() string) connect.Interceptor { return bearer(credential) }

type bearer func() string

func (b bearer) WrapUnary(next connect.UnaryFunc) connect.UnaryFunc {
	return func(ctx context.Context, req connect.AnyRequest) (connect.AnyResponse, error) {
		if c := b(); c != "" {
			req.Header().Set("Authorization", "Bearer "+c)
		}
		return next(ctx, req)
	}
}

func (b bearer) WrapStreamingClient(next connect.StreamingClientFunc) connect.StreamingClientFunc {
	return func(ctx context.Context, spec connect.Spec) connect.StreamingClientConn {
		conn := next(ctx, spec)
		if c := b(); c != "" {
			conn.RequestHeader().Set("Authorization", "Bearer "+c)
		}
		return conn
	}
}

func (b bearer) WrapStreamingHandler(next connect.StreamingHandlerFunc) connect.StreamingHandlerFunc {
	return next
}
