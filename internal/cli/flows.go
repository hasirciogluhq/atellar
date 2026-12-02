package cli

import (
	"fmt"
	"time"

	"connectrpc.com/connect"
	"github.com/spf13/cobra"

	v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"
)

func (e *env) flowsCmd() *cobra.Command {
	req := &v1.FlowsRequest{}
	var watch bool
	cmd := &cobra.Command{
		Use: "flows", Short: "Show recent network flows and drops, or follow them with --watch", Args: cobra.NoArgs,
		RunE: func(cmd *cobra.Command, _ []string) error {
			c, err := e.client()
			if err != nil {
				return err
			}
			t := newTable(e.out, "TIME", "NODE", "NAMESPACE", "CONTAINER", "PROTO", "SRC", "DST", "PACKETS", "BYTES", "VERDICT")
			row := func(f *v1.Flow) {
				verdict := enumName(f.GetVerdict())
				if f.GetDropReason() != "" {
					verdict += " (" + f.GetDropReason() + ")"
				}
				t.row(f.GetStartTime().AsTime().Local().Format(time.TimeOnly), f.GetNode(), f.GetNamespace(), f.GetContainer(), enumName(f.GetProtocol()),
					fmt.Sprintf("%s:%d", f.GetSrc(), f.GetSrcPort()), fmt.Sprintf("%s:%d", f.GetDst(), f.GetDstPort()),
					fmtInt(int64(f.GetPackets())), fmtInt(int64(f.GetBytes())), verdict)
			}
			if !watch {
				res, err := c.Flows.ListFlows(cmd.Context(), connect.NewRequest(req))
				if err != nil {
					return err
				}
				for _, f := range res.Msg.GetItems() {
					row(f)
				}
				return t.flush()
			}
			ctx, cancel := signalContext()
			defer cancel()
			s, err := c.Flows.WatchFlows(ctx, connect.NewRequest(req))
			if err != nil {
				return err
			}
			for s.Receive() {
				row(s.Msg())
				t.flush()
			}
			if ctx.Err() != nil {
				return nil
			}
			return s.Err()
		},
	}
	f := cmd.Flags()
	f.StringVarP(&req.Namespace, "namespace", "n", "", "only this namespace")
	f.StringVar(&req.Container, "container", "", "only this container")
	f.StringVar(&req.Node, "node", "", "only this node")
	f.Int32Var(&req.Limit, "limit", 100, "most recent flows to list")
	f.BoolVarP(&watch, "watch", "w", false, "follow new flows")
	return cmd
}

func (e *env) auditCmd() *cobra.Command {
	req := &v1.ListAuditRequest{}
	cmd := &cobra.Command{
		Use: "audit", Short: "Show the most recent writes to the Hub", Args: cobra.NoArgs,
		RunE: func(cmd *cobra.Command, _ []string) error {
			c, err := e.client()
			if err != nil {
				return err
			}
			res, err := c.Audit.ListAudit(cmd.Context(), connect.NewRequest(req))
			if err != nil {
				return err
			}
			t := newTable(e.out, "TIME", "SUBJECT", "ACTION", "NAMESPACE", "NAME", "RESULT")
			for _, a := range res.Msg.GetItems() {
				t.row(a.GetTime().AsTime().Local().Format(time.DateTime), a.GetSubject().GetType()+"/"+a.GetSubject().GetName(),
					a.GetAction(), a.GetNamespace(), a.GetName(), a.GetResult())
			}
			return t.flush()
		},
	}
	cmd.Flags().Int32Var(&req.Limit, "limit", 100, "entries to list")
	cmd.Flags().StringVar(&req.Subject, "subject", "", "only writes by this subject")
	return cmd
}
