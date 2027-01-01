// Copyright (c) 2027 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import type {ReactNode} from 'react';
import Layout from '@theme/Layout';
import Heading from '@theme/Heading';
import useBaseUrl from '@docusaurus/useBaseUrl';
import styles from './gallery.module.css';

type Shot = {
  src: string;
  caption: string;
};

const TOUR: Shot[] = [
  {src: '/00-overview.png', caption: 'Overview'},
  {src: '/01-volumes.png', caption: 'Volumes'},
  {src: '/02-observatory.png', caption: 'Live performance: pools'},
  {src: '/03-ceph.png', caption: 'Ceph'},
  {src: '/04-databridge.png', caption: 'Migrate: source databases'},
  {src: '/05-login.png', caption: 'Sign in'},
];

function ShotCard({shot}: {shot: Shot}) {
  const src = useBaseUrl(shot.src);
  return (
    <figure className={styles.shot}>
      <img src={src} alt={shot.caption} loading="lazy" />
      <figcaption>{shot.caption}</figcaption>
    </figure>
  );
}

export default function Gallery(): ReactNode {
  return (
    <Layout
      title="Gallery"
      description="A walkthrough of Atlas Storage Center, running on demo data from its fake drivers.">
      <header className={styles.header}>
        <div className="container">
          <p className={styles.eyebrow}>Product tour</p>
          <Heading as="h1">Atlas Storage Center</Heading>
          <p className={styles.lede}>
            The console running locally on demo data: the storage cluster and
            source databases shown are Atlas&apos;s fake drivers.
          </p>
        </div>
      </header>
      <main className={styles.main}>
        {TOUR.map((shot) => (
          <ShotCard key={shot.src} shot={shot} />
        ))}
      </main>
    </Layout>
  );
}
