package controller

import v1 "github.com/hasirciogluhq/atellar/api/atellar/v1"

// Deployment keeps `replicas` containers of the current revision, replacing
// old ones as a rolling update: at most replicas+max_surge containers exist
// and at least replicas-max_unavailable stay ready.
func Deployment(d *v1.Deployment, owned []*v1.Container) (Result, *v1.DeploymentStatus) {
	var res Result
	hist := d.GetHistory()
	if len(hist) == 0 {
		return res, nil
	}
	rev := hist[len(hist)-1].GetHash()
	r, surge, unavail := int(d.GetReplicas()), int(d.GetMaxSurge()), int(d.GetMaxUnavailable())
	if surge == 0 && unavail == 0 {
		surge = 1
	}
	var cur, old []*v1.Container
	for _, c := range owned {
		if c.GetRevision() == rev {
			cur = append(cur, c)
		} else {
			old = append(old, c)
		}
	}
	readyNow := count(owned, ready)
	if extra := len(cur) - r; extra > 0 {
		res.Delete = append(res.Delete, victims(cur)[:extra]...)
		cur = victims(cur)[extra:]
	}
	if n := min(r-len(cur), r+surge-len(cur)-len(old)); n > 0 {
		for range n {
			c := fromTemplate(d.GetMeta().GetNamespace(), Owner("deployment", d.GetMeta().GetName()), d.GetTemplate(), d.GetPlacement())
			c.Revision = rev
			res.Create = append(res.Create, c)
		}
	}
	// Old containers go when they are not ready anyway, or when enough
	// others stay ready.
	allowed := readyNow - (r - unavail)
	for _, c := range victims(old) {
		switch {
		case !ready(c):
			res.Delete = append(res.Delete, c)
		case allowed > 0:
			res.Delete = append(res.Delete, c)
			allowed--
		}
	}
	return res, &v1.DeploymentStatus{
		Replicas:        int32(len(owned)),
		ReadyReplicas:   int32(readyNow),
		UpdatedReplicas: int32(len(cur)),
	}
}
